use betterlite_http::proxy::UpstreamResponse;
use secrecy::{ExposeSecret as _, SecretString};
use serde_json::{Number, Value};
use std::str::{FromStr as _, from_utf8};
use thiserror::Error;

use crate::edenai_common::{
    EdenAiEnv, EdenAiError, MissingApiKey, authorized_headers, endpoint_url, get_error_class,
    reported_cost_from_bytes,
};
use crate::files::stream::flatten_headers;
use crate::openai_base_config::{Headers, Object};
use crate::openai_video_identifiers::multipart::MediaBody;
use crate::videos::create::{
    CreateVideoForm, VideoCreate, create_request as openai_create_request,
    create_response as openai_create_response,
};
use crate::videos::error::VideoError;
use crate::videos::list::{VideoList, list_response as openai_list_response};
use crate::videos::reply::VideoObject;
use crate::videos::status::status_response as openai_status_response;

mod tests;

const INPUT_REFERENCE: &str = "input_reference";

pub const USE_MULTIPART_FORM_DATA: bool = false;

#[derive(Debug, Error)]
pub enum EdenAiVideoError {
    #[error(transparent)]
    Video(#[from] VideoError),
    #[error(transparent)]
    EdenAi(#[from] EdenAiError),
    #[error(transparent)]
    MissingKey(#[from] MissingApiKey),
}

pub struct PlanInput<'request> {
    pub model: &'request str,
    pub headers: &'request Headers,
    pub api_key: Option<&'request SecretString>,
    pub litellm_params_api_key: Option<&'request SecretString>,
    pub api_base: Option<&'request str>,
    pub env: &'request EdenAiEnv,
}

pub struct VideoPlan {
    pub url: String,
    pub headers: Headers,
}

pub fn plan(input: &PlanInput<'_>) -> Result<VideoPlan, EdenAiVideoError> {
    let chosen = input
        .api_key
        .filter(|key| !key.expose_secret().is_empty())
        .or_else(|| {
            input
                .litellm_params_api_key
                .filter(|key| !key.expose_secret().is_empty())
        });
    let headers = authorized_headers(input.headers, chosen, input.model, input.env)?;
    let url = endpoint_url(input.api_base, "videos", input.env);
    Ok(VideoPlan { url, headers })
}

pub fn create_request<'media>(
    model: &str,
    prompt: &str,
    api_base: &str,
    options: &'media VideoCreate,
    input_reference: Option<MediaBody<'media>>,
) -> CreateVideoForm<'media> {
    let media = match options.extra.get(INPUT_REFERENCE) {
        Some(reference @ Value::Object(_)) => {
            let mut form = openai_create_request(model, prompt, api_base, options, None);
            form.fields
                .insert(INPUT_REFERENCE.to_owned(), reference.clone());
            return form;
        }
        Some(Value::String(text)) => input_reference.or(Some(MediaBody::Text(text))),
        None | Some(Value::Bool(_) | Value::Number(_) | Value::Array(_) | Value::Null) => {
            input_reference
        }
    };
    openai_create_request(model, prompt, api_base, options, media)
}

#[must_use]
pub fn usage_with_reported_cost(usage: Option<&Object>, body: &[u8]) -> Object {
    let mut rebuilt = usage.cloned().unwrap_or_default();
    rebuilt.retain(|_key, value| !value.is_null());
    if let Some(cost) = reported_cost_from_bytes(body)
        && let Ok(written) = Number::from_str(&cost.normalize().to_string())
    {
        rebuilt.insert(
            "provider_reported_cost_usd".to_owned(),
            Value::Number(written),
        );
    }
    rebuilt
}

pub fn create_response(
    model: &str,
    body: &[u8],
    provider: Option<&str>,
) -> Result<VideoObject, VideoError> {
    let mut video = openai_create_response(model, body, provider)?;
    video.usage = Some(usage_with_reported_cost(video.usage.as_ref(), body));
    Ok(video)
}

fn check_status(status: u16, body: &[u8], headers: &Headers) -> Result<(), EdenAiError> {
    if !(400..600).contains(&status) {
        return Ok(());
    }
    let message = from_utf8(body).map_or_else(
        |_not_text| format!("{} bytes that are not UTF-8", body.len()),
        str::to_owned,
    );
    Err(get_error_class(&message, status, Some(headers)))
}

pub fn status_response(
    status: u16,
    body: &[u8],
    provider: Option<&str>,
    headers: &Headers,
) -> Result<VideoObject, EdenAiVideoError> {
    check_status(status, body, headers)?;
    let mut video = openai_status_response(body, provider)?;
    video.usage = Some(usage_with_reported_cost(video.usage.as_ref(), body));
    Ok(video)
}

pub fn content_response(raw: &UpstreamResponse) -> Result<Vec<u8>, EdenAiVideoError> {
    let headers = flatten_headers(&raw.headers).into_iter().collect();
    check_status(raw.status, &raw.body, &headers)?;
    Ok(raw.body.clone())
}

pub fn list_response(
    status: u16,
    body: &[u8],
    provider: Option<&str>,
    headers: &Headers,
) -> Result<VideoList, EdenAiVideoError> {
    check_status(status, body, headers)
        .map_err(EdenAiVideoError::from)
        .and_then(|()| openai_list_response(body, provider).map_err(EdenAiVideoError::from))
}
