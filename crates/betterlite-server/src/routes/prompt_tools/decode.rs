use std::fmt;
use std::path::Path;

use betterlite_core::api::api_boundaries::{
    ApiBoundariesInput, ApiLimitError, ApiLimits, JsonBoundary,
};
use betterlite_core::api::request_form::values::PartValue;
use betterlite_core::api::upload_filename::{UploadFilenameError, safe_filename};
use betterlite_models::prompt_contracts::TestPromptRequest;
use betterlite_prompts::arguments::json::Object;
use betterlite_prompts::dotprompt_templates::preview::{PreviewError, convert};
use betterlite_server_base::request_form::{RequestFormError, decode_request_form};
use serde::Serialize;
use thiserror::Error;

#[derive(Error)]
pub(crate) enum DecodeError {
    #[error("request body too large")]
    Limit(#[from] ApiLimitError),
    #[error("invalid prompt preview request")]
    Json(#[from] serde_json::Error),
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
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, formatter)
    }
}

#[derive(Serialize)]
pub(crate) struct Converted {
    prompt_id: String,
    json_data: Object,
}

impl fmt::Debug for Converted {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.debug_struct("Converted").finish_non_exhaustive()
    }
}

pub(crate) fn decode_preview_body(
    body: &[u8],
    limits: &ApiLimits,
) -> Result<TestPromptRequest, DecodeError> {
    limits.check(ApiBoundariesInput::Json(JsonBoundary {
        known_bytes: body.len(),
    }))?;
    Ok(serde_json::from_slice(body)?)
}

pub(crate) fn decode_prompt_upload(
    content_type: &[u8],
    body: &[u8],
    limits: &ApiLimits,
) -> Result<Converted, DecodeError> {
    limits.check(ApiBoundariesInput::Json(JsonBoundary {
        known_bytes: body.len(),
    }))?;
    let parts = decode_request_form(body, content_type, limits)?;
    let part = parts
        .items
        .into_iter()
        .rfind(|field| field.name == "file")
        .ok_or(DecodeError::MissingFile)?;
    let PartValue::Upload(upload) = part.value else {
        return Err(DecodeError::MissingFile);
    };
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
