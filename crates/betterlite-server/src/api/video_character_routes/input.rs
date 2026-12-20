use std::collections::BTreeMap;

use axum::Json;
use axum::http::{HeaderValue, StatusCode, header::CONTENT_TYPE, request::Parts};
use axum::response::{IntoResponse as _, Response};
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::request_body::{DecodedJson, ParsedBody, RequestBodyInput, form_body};
use betterlite_core::api::request_form::values::{FormParts, PartValue, UploadFile};
use betterlite_core::api::response_id_traversal::response_id::{ResponseRewriteError, transcode};
use betterlite_core::api::video_records::VideoRecordError;
// ast-grep-ignore: no-long-names - B3330 names the shared target selector
use betterlite_core::api::video_records::helpers::extract_model_from_target_model_names as target_model;
use betterlite_core::api::video_records::helpers::{
    CharacterResponse,
    // ast-grep-ignore: no-long-names - B3330 names the shared response encoder
    encode_character_id_in_response as encode_id,
    get_custom_provider_from_data,
};
use betterlite_core::api::video_router_calls::types::VideoUpload;
use betterlite_models::decisions::{Extra, Json as Field};
use betterlite_openai::openai_base_config::Object;
use betterlite_openai::openai_video_identifiers::ids::decode_character_id;
use serde::Serialize;

use crate::api::provider_hints::{provider_from_body, provider_from_headers, provider_from_query};
use crate::api::vector_file_routes::failure::detail_response;
use crate::api::vector_store_routes::validate_destination;
use crate::error_handlers::request::{LocationPart, ValidationIssue};
use crate::request_body::decode_request_body;
use crate::request_form::{RequestFormError, decode_request_form};

const PROVIDER: &str = "custom_llm_provider";

pub(super) trait Resolver: Send + Sync {
    fn resolve(&self, id: &str) -> Option<String>;
}

#[derive(Debug)]
pub(super) struct Input {
    pub(super) data: Object,
    pub(super) video: Option<VideoUpload>,
    pub(super) encoding: Option<Encoding>,
}

#[derive(Debug)]
pub(super) enum Encoding {
    Create {
        provider: String,
        model: Option<String>,
    },
    Get {
        provider: String,
        model: Option<String>,
    },
}

#[derive(Debug, thiserror::Error)]
pub(super) enum InputError {
    #[error(transparent)]
    Record(#[from] VideoRecordError),
    #[error(transparent)]
    Conversion(#[from] ResponseRewriteError),
}

impl Encoding {
    pub(super) fn apply(&self, body: &mut Object, hidden: &Object) -> Result<(), InputError> {
        let (provider, model) = match self {
            Self::Create { provider, model } => (
                text(hidden, PROVIDER).unwrap_or(provider),
                text(hidden, "model_id").or(model.as_deref()),
            ),
            Self::Get { provider, model } => (provider.as_str(), model.as_deref()),
        };
        let mut fields: Extra = transcode(body)?;
        encode_id(CharacterResponse::Fields(&mut fields), provider, model)?;
        *body = transcode(&fields)?;
        Ok(())
    }
}

fn text<'data>(data: &'data Object, field: &str) -> Option<&'data str> {
    data.get(field)
        .and_then(JsonValue::as_str)
        .filter(|value| !value.is_empty())
}

fn hint(parts: &Parts) -> Option<String> {
    provider_from_headers(&parts.headers)
        .filter(|value| !value.is_empty())
        .or_else(|| provider_from_query(parts.uri.query()).filter(|value| !value.is_empty()))
}

#[derive(Serialize)]
struct Validation {
    detail: Vec<ValidationIssue>,
}

fn invalid(missing: &[&str]) -> Box<Response> {
    let detail = missing
        .iter()
        .map(|name| ValidationIssue {
            error_type: "missing".to_owned(),
            loc: vec![
                LocationPart::Field("body".to_owned()),
                LocationPart::Field((*name).to_owned()),
            ],
            msg: "Field required".to_owned(),
        })
        .collect();
    let body = Json(Validation { detail });
    Box::new((StatusCode::UNPROCESSABLE_ENTITY, body).into_response())
}

fn required(form: FormParts) -> Result<(Object, UploadFile), Box<Response>> {
    let mut fields = BTreeMap::new();
    let mut video = None;
    for part in form.items {
        match part.value {
            PartValue::Text(value) => {
                fields.insert(part.name, value);
            }
            PartValue::Upload(upload) if part.name == "video" => video = Some(upload),
            PartValue::Upload(_) => {
                return Err(Box::new(detail_response(
                    422,
                    &format!("unexpected upload {}", part.name),
                )));
            }
        }
    }
    let missing_name = fields.get("name").is_none_or(String::is_empty);
    let upload = match (video, missing_name) {
        (Some(file), false) => file,
        (None, true) => return Err(invalid(&["video", "name"])),
        (None, false) => return Err(invalid(&["video"])),
        (Some(_), true) => return Err(invalid(&["name"])),
    };
    let data =
        form_body(&fields).map_err(|error| Box::new(detail_response(400, &error.to_string())))?;
    Ok((data.into_iter().collect(), upload))
}

fn create_fields(parts: &Parts, data: &mut Object) -> Result<Option<Encoding>, InputError> {
    let fields: Extra = transcode(data)?;
    let target = target_model(fields.get("target_model_names").unwrap_or(&Field::Null))?
        .filter(|value| !value.is_empty());
    if let Some(name) = &target
        && text(data, "model").is_none()
    {
        data.insert("model".to_owned(), JsonValue::from(name.clone()));
    }
    let provider = match hint(parts) {
        Some(value) => value,
        None => get_custom_provider_from_data(&fields)?
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| "openai".to_owned()),
    };
    data.insert(PROVIDER.to_owned(), JsonValue::from(provider.clone()));
    Ok(target.map(|_name| Encoding::Create {
        provider,
        model: text(data, "model").map(str::to_owned),
    }))
}

pub(super) fn create(parts: &Parts, bytes: &[u8]) -> Result<Input, Box<Response>> {
    let content_type = parts
        .headers
        .get(CONTENT_TYPE)
        .map(HeaderValue::as_bytes)
        .unwrap_or_default();
    let form = match decode_request_form(bytes, content_type, &ApiLimits::default()) {
        Ok(form) => form,
        Err(RequestFormError::ContentType) => FormParts::default(),
        Err(error) => return Err(Box::new(detail_response(400, &error.to_string()))),
    };
    let (mut data, file) = required(form)?;
    if let Some(cached) = cached_body(parts) {
        data.extend(cached.visible());
    }
    validate_destination(&data)?;
    let encoding = create_fields(parts, &mut data)
        .map_err(|error| Box::new(detail_response(400, &error.to_string())))?;
    Ok(Input {
        data,
        video: Some(VideoUpload {
            field: "video".to_owned(),
            filename: file.filename,
            bytes: file.content,
            content_type: file.content_type,
        }),
        encoding,
    })
}

fn cached_body(parts: &Parts) -> Option<&ParsedBody> {
    parts
        .extensions
        .get::<RequestBodyInput>()?
        .cached_body
        .as_ref()
}

fn body_provider(parts: &Parts, bytes: &[u8]) -> Result<Option<String>, Box<Response>> {
    let fields = if let Some(cached) = cached_body(parts) {
        cached.visible()
    } else {
        match decode_request_body(bytes, &ApiLimits::default()) {
            Ok(DecodedJson::Parsed { body, .. }) => body,
            Ok(DecodedJson::Unreadable(_)) => return Ok(None),
            Err(error) => return Err(Box::new(detail_response(400, &error.to_string()))),
        }
    };
    match provider_from_body(&fields) {
        Some(JsonValue::String(value)) => Ok(Some(value.clone()).filter(|name| !name.is_empty())),
        None | Some(JsonValue::Null) => Ok(None),
        Some(_) => Err(Box::new(detail_response(
            400,
            "custom_llm_provider must be a string",
        ))),
    }
}

pub(super) fn get(
    parts: &Parts,
    bytes: &[u8],
    id: &str,
    resolver: Option<&dyn Resolver>,
) -> Result<Input, Box<Response>> {
    let decoded = decode_character_id(id);
    let raw = if decoded.character_id.is_empty() {
        id.to_owned()
    } else {
        decoded.character_id
    };
    let from_id = decoded
        .custom_llm_provider
        .filter(|value| !value.is_empty());
    let supplied = match hint(parts) {
        Some(value) => Some(value),
        None => body_provider(parts, bytes)?,
    };
    let provider = supplied
        .or_else(|| from_id.clone())
        .unwrap_or_else(|| "openai".to_owned());
    let mut data = Object::new();
    data.insert("character_id".to_owned(), JsonValue::from(raw));
    data.insert(PROVIDER.to_owned(), JsonValue::from(provider.clone()));
    let model = decoded
        .model_id
        .as_deref()
        .filter(|value| !value.is_empty())
        .and_then(|model_id| resolver?.resolve(model_id));
    if let Some(name) = model.filter(|value| !value.is_empty()) {
        data.insert("model".to_owned(), JsonValue::from(name));
    }
    let encoding = id.starts_with("character_").then(|| Encoding::Get {
        provider: from_id.unwrap_or(provider),
        model: decoded.model_id,
    });
    Ok(Input {
        data,
        video: None,
        encoding,
    })
}
