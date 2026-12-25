use std::fmt;
use std::path::Path;

use betterlite_core::api::api_boundaries::{
    ApiBoundariesInput, ApiLimitError, ApiLimits, JsonBoundary,
};
use betterlite_core::api::request_form::values::{PartValue, UploadFile};
use betterlite_core::api::upload_filename::{UploadFilenameError, safe_filename};
use betterlite_models::decisions::Json;
use betterlite_models::prompt_contracts::{PromptParams, TestPromptRequest};
use betterlite_prompts::arguments::json::Object;
use betterlite_prompts::dotprompt_templates::preview::{PreviewError, convert};
use betterlite_server_base::json_body::{BodyError, decode_body};
use betterlite_server_base::request_form::{
    MAX_FORM_FIELDS, RequestFormError, decode_request_form,
};
use serde::de::IgnoredAny;
use serde::{Deserialize, Serialize};
use thiserror::Error;

#[derive(Error)]
pub(crate) enum DecodeError {
    #[error("request body too large")]
    Limit(#[from] ApiLimitError),
    #[error("invalid prompt preview request")]
    Json {
        #[source]
        source: Box<BodyError>,
        issue: Box<ValidationIssue>,
    },
    #[error("could not encode the validation error")]
    Validation(#[from] serde_json::Error),
    #[error("invalid multipart upload")]
    Form(#[from] RequestFormError),
    #[error("file is required")]
    MissingFile,
    #[error("file must have a .prompt extension")]
    Extension,
    #[error("invalid upload name")]
    Filename(#[from] UploadFilenameError),
    #[error("could not convert the uploaded prompt")]
    Conversion(#[from] PreviewError),
}

impl fmt::Debug for DecodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

#[derive(Serialize)]
pub(crate) struct Converted {
    prompt_id: String,
    json_data: Object,
}

impl fmt::Debug for Converted {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Converted").finish_non_exhaustive()
    }
}

pub(crate) fn decode_preview_body(
    body: &[u8],
    limits: &ApiLimits,
) -> Result<TestPromptRequest, DecodeError> {
    limits.check(ApiBoundariesInput::Json(JsonBoundary {
        known_bytes: body.len(),
    }))?;
    // Serde can also deserialize a struct from a positional array. FastAPI requires an object.
    let object = body.trim_ascii_start().starts_with(b"{");
    let source = if object {
        match decode_body(body) {
            Ok(request) => return Ok(request),
            Err(error) => error.typed(&[]),
        }
    } else {
        match decode_body::<IgnoredAny>(body) {
            Ok(_) => BodyError::value_error(&["body"], "Expected an object".to_owned()),
            Err(error) => error.typed(&[]),
        }
    };
    // BodyError exposes its typed location on the wire, but omits FastAPI's input field.
    let mut issue: ValidationIssue = serde_json::from_slice(&serde_json::to_vec(&source)?)?;
    issue.input = Some(issue.invalid_input(body));
    issue.classify(!body.is_empty() && !object);
    Err(DecodeError::Json {
        source: Box::new(source),
        issue: Box::new(issue),
    })
}

#[derive(Serialize, Deserialize)]
pub(crate) struct ValidationIssue {
    #[serde(rename = "type")]
    kind: String,
    loc: Vec<Location>,
    msg: String,
    input: Option<Json>,
}

#[derive(Serialize, Deserialize)]
#[serde(untagged)]
enum Location {
    Name(String),
    Index(usize),
}

impl ValidationIssue {
    fn classify(&mut self, non_object: bool) {
        let (kind, message) = match self.loc.as_slice() {
            [_] if non_object => (
                "model_attributes_type",
                "Input should be a valid dictionary or object to extract fields from",
            ),
            [_, Location::Name(field)] if field == "prompt_variables" => {
                ("dict_type", "Input should be a valid dictionary")
            }
            [_, Location::Name(_), Location::Index(_)] => {
                ("dict_type", "Input should be a valid dictionary")
            }
            _ if self.kind == "value_error" => ("value_error", "Invalid field value"),
            _ => return,
        };
        kind.clone_into(&mut self.kind);
        message.clone_into(&mut self.msg);
    }

    fn invalid_input(&self, body: &[u8]) -> Json {
        if self.kind == "json_invalid" {
            return Json::Text(String::new());
        }
        let Ok(mut value) = serde_json::from_slice::<Json>(body) else {
            return Json::Null;
        };
        for part in self.loc.iter().skip(1) {
            value = match (value, part) {
                (Json::Object(mut object), Location::Name(key)) => object
                    .shift_remove(key)
                    .unwrap_or_else(|| Json::Object(PromptParams::new())),
                (Json::List(items), Location::Index(index)) => {
                    items.into_iter().nth(*index).unwrap_or(Json::Null)
                }
                _ => return Json::Null,
            };
        }
        // Never echo prompt text, credentials or other fields alongside an invalid value.
        match value {
            Json::Bool(_) | Json::Number(_) | Json::Null => value,
            Json::Text(_) => Json::Text(String::new()),
            Json::List(_) => Json::List(Vec::new()),
            Json::Object(_) => Json::Object(PromptParams::new()),
        }
    }
}

fn file_upload(
    content_type: &[u8],
    body: &[u8],
    limits: &ApiLimits,
) -> Result<UploadFile, DecodeError> {
    limits.check(ApiBoundariesInput::Json(JsonBoundary {
        known_bytes: body.len(),
    }))?;
    let form_limits = ApiLimits {
        max_items: MAX_FORM_FIELDS,
        ..*limits
    };
    let parts = match decode_request_form(body, content_type, &form_limits) {
        Err(RequestFormError::ContentType)
            if !content_type
                .split(|byte| *byte == b';')
                .next()
                .unwrap_or_default()
                .trim_ascii()
                .eq_ignore_ascii_case(b"multipart/form-data") =>
        {
            return Err(DecodeError::MissingFile);
        }
        result => result?,
    };
    let part = parts
        .items
        .into_iter()
        .rfind(|field| field.name == "file")
        .ok_or(DecodeError::MissingFile)?;
    let PartValue::Upload(upload) = part.value else {
        return Err(DecodeError::MissingFile);
    };
    if upload.filename.is_empty() && upload.content.is_empty() {
        return Err(DecodeError::MissingFile);
    }
    Ok(upload)
}

pub(crate) fn decode_prompt_upload(
    content_type: &[u8],
    body: &[u8],
    limits: &ApiLimits,
) -> Result<Converted, DecodeError> {
    let upload = file_upload(content_type, body, limits)?;
    if !upload.filename.ends_with(".prompt") {
        return Err(DecodeError::Extension);
    }
    let basename = safe_filename(&upload.filename)?;
    let stem = Path::new(&basename)
        .file_stem()
        .and_then(|name| name.to_str())
        .ok_or(DecodeError::Extension)?;
    Ok(Converted {
        prompt_id: stem.to_owned(),
        json_data: convert(&upload.content)?,
    })
}
