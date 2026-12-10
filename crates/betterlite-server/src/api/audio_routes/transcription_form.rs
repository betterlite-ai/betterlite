use super::calls::{AudioCallType, AudioFailure, HttpFailure, generic_failure, text_field};
use super::headers::fill_user;
use super::render;
use crate::auth::auth_identity::AuthContext;
use crate::request_form::{
    FORM_CONTENT_TYPES, RequestFormError, decode_request_form, validation_body,
};
use axum::Json as AxumJson;
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse as _, Response};
use betterlite_config::types::Config;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::request_destination::model::{
    InferenceModelKind, ModelDefaults, resolve_inference_model,
};
use betterlite_core::api::request_form::file_size::{
    ModelUploadLimits, UploadErrorFacts, UploadLimit, UploadSizeCheck, check_file_size_under_limit,
};
use betterlite_core::api::request_form::values::{
    FormFields, FormValue, UploadFile, get_form_data,
};
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use std::collections::BTreeSet;
pub(super) const FILE_FIELD: &str = "file";
const FORM_BODY_LIMIT: usize = 17 * 1024 * 1024;
const MAX_FORM_FIELDS: usize = 1000;
const UPLOAD_SAFETY_CAP: usize = 16 * 1024 * 1024;
pub(super) const UPLOAD_SAFETY_LIMITS: ApiLimits = ApiLimits {
    max_json_bytes: UPLOAD_SAFETY_CAP,
    max_event_bytes: 1024 * 1024,
    max_items: 64 * 1024,
};
pub(super) const FORM_LIMITS: ApiLimits = ApiLimits {
    max_json_bytes: FORM_BODY_LIMIT,
    max_event_bytes: FORM_BODY_LIMIT,
    max_items: MAX_FORM_FIELDS,
};
const UNREADABLE_BODY: &str = "There was an error parsing the body";
const TOO_MANY_FIELDS: &str = "Too many fields. Maximum number of fields is 1000.";
pub(super) fn transcription_data(
    fields: &FormFields,
    config: &Config,
    user_model: Option<&str>,
    caller: Option<&AuthContext>,
    call_id: &str,
) -> JsonObject {
    let mut data = JsonObject::new();
    for (name, value) in fields {
        if name == FILE_FIELD {
            continue;
        }
        data.insert(name.clone(), form_json(value));
    }
    data.insert(
        String::from("litellm_call_id"),
        Json::Text(call_id.to_owned()),
    );
    fill_user(&mut data, caller);
    let moderation = &config.sections.moderation_model;
    let defaults = ModelDefaults {
        completion_model: moderation.completion_model.clone(),
        image_generation_model: moderation.image_generation_model.clone(),
        moderation_model: moderation.moderation_model.clone(),
    };
    let resolved = resolve_inference_model(
        text_field(&data, "model"),
        &defaults,
        user_model,
        None,
        InferenceModelKind::Moderation,
    );
    data.insert(
        String::from("model"),
        resolved.map_or(Json::Null, Json::Text),
    );
    data
}
fn form_json(value: &FormValue) -> Json {
    match value {
        FormValue::Text(text) => Json::Text(text.clone()),
        FormValue::Upload(upload) => {
            let mut object = JsonObject::new();
            object.insert(
                String::from("filename"),
                Json::Text(upload.filename.clone()),
            );
            Json::Object(object)
        }
        FormValue::List(items) => Json::List(items.iter().map(form_json).collect()),
        FormValue::Number(number) => Json::Number(number.clone()),
        FormValue::Other(json) => json.clone(),
        FormValue::NonFinite(non_finite) => Json::Text(non_finite.token().to_owned()),
    }
}
pub(super) fn check_upload_size(
    data: &mut JsonObject,
    upload: &UploadFile,
    config: &Config,
    call_id: &str,
    include_call_id: bool,
) -> Result<(), Box<Response>> {
    let router_names = router_limit_names(config);
    let entries: Vec<(String, Option<f64>)> = config
        .model_list
        .iter()
        .map(|deployment| deployment.model_name.clone())
        .zip(config.sections.request_form.deployments.iter().copied())
        .collect();
    let router_limits = DeploymentUploadLimits { entries };
    let router: Option<&dyn ModelUploadLimits> = text_field(data, "model")
        .is_some()
        .then_some(&router_limits);
    let check = check_file_size_under_limit(UploadSizeCheck {
        request_data: data,
        file_size: upload.size,
        router_names: &router_names,
        router,
        limits: &UPLOAD_SAFETY_LIMITS,
    });
    let Err(error) = check else {
        return Ok(());
    };
    Err(Box::new(render::refused(
        error.facts(),
        error.to_string(),
        call_id,
        include_call_id,
    )))
}
fn router_limit_names(config: &Config) -> BTreeSet<String> {
    config
        .model_list
        .iter()
        .map(|deployment| deployment.model_name.clone())
        .collect()
}
pub(super) fn parse_form(
    headers: &HeaderMap,
    body: &[u8],
    call_id: &str,
    include_call_id: bool,
) -> Result<FormFields, Box<Response>> {
    let Some(content_type) = form_content_type(headers) else {
        return Err(Box::new(validation_response()));
    };
    let parts = decode_request_form(body, content_type.as_bytes(), &FORM_LIMITS)
        .map_err(|error| Box::new(form_decode_failure(&error, call_id, include_call_id)))?;
    get_form_data(&parts).map_err(|error| {
        let failure =
            AudioFailure::Other(generic_failure(error.to_string(), None, None, None, None));
        Box::new(render::failure(
            AudioCallType::Transcription,
            failure,
            call_id,
            include_call_id,
        ))
    })
}
fn form_decode_failure(error: &RequestFormError, call_id: &str, include_call_id: bool) -> Response {
    match error {
        RequestFormError::BodyTooLarge => render::refused(
            UploadErrorFacts {
                status: 413,
                error_type: "invalid_request_error",
                param: "body",
                code: "request_too_large",
            },
            String::from("request form body is too large"),
            call_id,
            include_call_id,
        ),
        RequestFormError::TooManyParts => render::failure(
            AudioCallType::Transcription,
            form_failure(TOO_MANY_FIELDS),
            call_id,
            include_call_id,
        ),
        RequestFormError::ContentType
        | RequestFormError::InvalidBody
        | RequestFormError::MissingName
        | RequestFormError::UnsupportedContentType(_)
        | RequestFormError::RequestBody(_) => render::failure(
            AudioCallType::Transcription,
            form_failure(UNREADABLE_BODY),
            call_id,
            include_call_id,
        ),
    }
}
fn form_failure(detail: &str) -> AudioFailure {
    AudioFailure::Http(Box::new(HttpFailure {
        status: 400,
        detail: detail.to_owned(),
        headers: HeaderMap::new(),
    }))
}
fn form_content_type(headers: &HeaderMap) -> Option<&str> {
    let text = headers.get(header::CONTENT_TYPE)?.to_str().ok()?;
    let media_type = text.split(';').next().unwrap_or_default().trim();
    FORM_CONTENT_TYPES
        .iter()
        .copied()
        .any(|accepted| media_type.eq_ignore_ascii_case(accepted))
        .then_some(text)
}
pub(super) fn file_upload(fields: &FormFields) -> Option<&UploadFile> {
    match fields.get(FILE_FIELD) {
        Some(FormValue::Upload(upload)) => Some(upload),
        Some(
            FormValue::Text(_)
            | FormValue::List(_)
            | FormValue::Number(_)
            | FormValue::Other(_)
            | FormValue::NonFinite(_),
        )
        | None => None,
    }
}
pub(super) fn validation_response() -> Response {
    (
        StatusCode::UNPROCESSABLE_ENTITY,
        AxumJson(validation_body(&[FILE_FIELD])),
    )
        .into_response()
}
struct DeploymentUploadLimits {
    entries: Vec<(String, Option<f64>)>,
}
impl ModelUploadLimits for DeploymentUploadLimits {
    fn upload_limit_mebibytes(&self, model: &str) -> UploadLimit {
        match self
            .entries
            .iter()
            .find(|(name, _limit)| name == model)
            .map(|(_name, limit)| limit)
        {
            Some(Some(limit)) => UploadLimit::Configured(*limit),
            Some(None) | None => UploadLimit::Absent,
        }
    }
}
