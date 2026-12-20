use std::collections::BTreeMap;

use super::reply::exception;
use crate::api::provider_hints::{provider_from_headers, provider_from_query};
use crate::request_body::decode_request_body;
use crate::request_form::{RequestFormError, decode_request_form};
use axum::http::request::Parts;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::request_body::{
    DecodedJson, MediaTypeKind, RequestBodyError, classify_media_type, form_body,
};
use betterlite_core::api::request_form::values::PartValue;
use betterlite_core::api::response_id_traversal::response_id::{ResponseRewriteError, transcode};
use betterlite_core::api::video_records::{
    VideoRecordError,
    helpers::{get_custom_provider_from_data, video_reference_to_id},
};
use betterlite_core::api::video_router_calls::types::{VideoCallArgs, VideoUpload};
use betterlite_core::operation::video_edit::Job;
use betterlite_error::proxy_exception::{ExceptionCode, ProxyException, ProxyExceptionInit};
use betterlite_openai::openai_video_identifiers::ids::decode_video_id_with_provider;

#[derive(Debug, thiserror::Error)]
pub(super) enum InputError {
    #[error(transparent)]
    Body(#[from] RequestBodyError),
    #[error(transparent)]
    Form(#[from] RequestFormError),
    #[error(transparent)]
    Reference(#[from] VideoRecordError),
    #[error(transparent)]
    Data(#[from] ResponseRewriteError),
    #[error("unexpected upload {0}")]
    Upload(String),
}

impl InputError {
    pub(super) fn exception(&self) -> ProxyException {
        let facts = match self {
            Self::Body(error) | Self::Form(RequestFormError::RequestBody(error)) => error.facts(),
            Self::Form(_) => RequestBodyError::UndecodedForm.facts(),
            Self::Reference(_) | Self::Data(_) | Self::Upload(_) => {
                return exception(400, self.to_string());
            }
        };
        ProxyException::new(ProxyExceptionInit {
            message: self.to_string(),
            error_type: facts.error_type.to_owned(),
            param: Some(facts.param.to_owned()),
            code: ExceptionCode::Status(i64::from(facts.status)),
            openai_code: Some(facts.code.to_owned()),
            headers: BTreeMap::new(),
            provider_specific_fields: BTreeMap::new(),
        })
    }
}

type Resolver<'request> = dyn Fn(&str) -> Option<String> + 'request;

pub(super) fn prepare(
    parts: &Parts,
    body: &[u8],
    job: Job,
    resolve: Option<&Resolver<'_>>,
) -> Result<VideoCallArgs, InputError> {
    let mime = parts
        .headers
        .get("content-type")
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default();
    let mut args = read(mime, body, job)?;
    let data = &mut args.fields;
    let reference = data.remove("video").unwrap_or(JsonValue::Null);
    let id = video_reference_to_id(&transcode(&reference)?)?.unwrap_or_default();
    let decoded = decode_video_id_with_provider(&id);
    data.insert("video_id".to_owned(), JsonValue::String(id));
    let present = |name: &String| !name.is_empty();
    let hint = provider_from_headers(&parts.headers)
        .filter(present)
        .or_else(|| provider_from_query(parts.uri.query()).filter(present));
    let provider = match hint {
        Some(name) => name,
        None => get_custom_provider_from_data(&transcode(data)?)?
            .filter(present)
            .or_else(|| decoded.custom_llm_provider.filter(present))
            .unwrap_or_else(|| "openai".to_owned()),
    };
    data.insert(
        "custom_llm_provider".to_owned(),
        JsonValue::String(provider),
    );
    if let Some(model) = decoded
        .model_id
        .filter(present)
        .and_then(|key| (resolve?)(&key))
        .filter(present)
    {
        data.insert("model".to_owned(), JsonValue::String(model));
    }
    Ok(args)
}

fn read(mime: &str, body: &[u8], job: Job) -> Result<VideoCallArgs, InputError> {
    let limits = ApiLimits::default();
    let mut uploads = Vec::new();
    let fields = if classify_media_type(mime) == MediaTypeKind::Form {
        let form = decode_request_form(body, mime.as_bytes(), &limits)?;
        let parts = form.items.into_iter().map(|part| (part.name, part.value));
        let texts = form_fields(parts.collect(), job, &mut uploads)?;
        form_body(&texts)?
    } else {
        match decode_request_body(body, &limits)? {
            DecodedJson::Parsed { body: fields, .. } => fields,
            DecodedJson::Unreadable(_) => BTreeMap::new(),
        }
    };
    Ok(VideoCallArgs {
        fields: fields.into_iter().collect(),
        uploads,
        specific_deployment: false,
    })
}

fn form_fields(
    parts: BTreeMap<String, PartValue>,
    job: Job,
    uploads: &mut Vec<VideoUpload>,
) -> Result<BTreeMap<String, String>, InputError> {
    let mut texts = BTreeMap::new();
    for (name, value) in parts {
        match value {
            PartValue::Text(text) => {
                texts.insert(name, text);
            }
            PartValue::Upload(file) => {
                if name != "video" {
                    return Err(InputError::Upload(name));
                }
                // B1101 already buffered the named file. Keep binary data out of the JSON map.
                if matches!(job, Job::Edit) && !file.content.is_empty() {
                    uploads.push(VideoUpload {
                        field: name,
                        filename: file.filename,
                        content_type: file.content_type,
                        bytes: file.content,
                    });
                }
            }
        }
    }
    Ok(texts)
}
