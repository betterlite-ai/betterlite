use secrecy::{ExposeSecret as _, SecretString};
use serde_json::{Number, Value};
use std::str::{FromStr as _, from_utf8};
use thiserror::Error;

use crate::edenai_common::{
    EdenAiEnv, EdenAiError, MissingApiKey, authorized_headers, endpoint_url, get_error_class,
    reported_cost_from_bytes,
};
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

const COST_FIELD: &str = "provider_reported_cost_usd";
const INPUT_REFERENCE: &str = "input_reference";
const VIDEOS_PATH: &str = "videos";

// Eden takes multipart off entirely, so a create body is always JSON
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

// validate_environment takes the explicit key, else litellm_params.api_key; get_complete_url ignores the model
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
    let url = endpoint_url(input.api_base, VIDEOS_PATH, input.env);
    Ok(VideoPlan { url, headers })
}

// transform_video_create_request: a JSON reference object stays a field, and anything else is B525's file part
pub fn create_request<'media>(
    model: &str,
    prompt: &str,
    api_base: &str,
    options: &'media VideoCreate,
    input_reference: Option<MediaBody<'media>>,
) -> CreateVideoForm<'media> {
    match options.extra.get(INPUT_REFERENCE) {
        Some(reference @ Value::Object(_)) => {
            let mut form = openai_create_request(model, prompt, api_base, options, None);
            form.fields
                .insert(INPUT_REFERENCE.to_owned(), reference.clone());
            form
        }
        Some(Value::String(text)) => openai_create_request(
            model,
            prompt,
            api_base,
            options,
            input_reference.or(Some(MediaBody::Text(text))),
        ),
        None | Some(Value::Bool(_) | Value::Number(_) | Value::Array(_) | Value::Null) => {
            openai_create_request(model, prompt, api_base, options, input_reference)
        }
    }
}

// _usage_with_reported_cost: the existing usage entries plus Eden's cost, every null entry dropped
#[must_use]
pub fn usage_with_reported_cost(usage: Option<&Object>, body: &[u8]) -> Object {
    let mut rebuilt = usage.cloned().unwrap_or_default();
    rebuilt.retain(|_key, value| !value.is_null());
    if let Some(cost) = reported_cost_from_bytes(body)
        && let Ok(written) = Number::from_str(&cost.normalize().to_string())
    {
        rebuilt.insert(COST_FIELD.to_owned(), Value::Number(written));
    }
    rebuilt
}

// transform_video_create_response: B525's reply with the usage rebuilt from the body's own cost
pub fn create_response(
    model: &str,
    body: &[u8],
    provider: Option<&str>,
) -> Result<VideoObject, VideoError> {
    let mut video = openai_create_response(model, body, provider)?;
    video.usage = Some(usage_with_reported_cost(video.usage.as_ref(), body));
    Ok(video)
}

// LiteLLM's raise_for_status: httpx raises only on a 4xx or 5xx, and it happens before the body is read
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

// transform_video_status_retrieve_response: check the status, then B525's reply with the cost rebuilt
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

// transform_video_content_response: the body bytes, once the status is known to be a success
pub fn content_response(
    status: u16,
    body: &[u8],
    headers: &Headers,
) -> Result<Vec<u8>, EdenAiVideoError> {
    check_status(status, body, headers)?;
    Ok(body.to_vec())
}

// transform_video_list_response: check the status, then B525's list
pub fn list_response(
    status: u16,
    body: &[u8],
    provider: Option<&str>,
    headers: &Headers,
) -> Result<VideoList, EdenAiVideoError> {
    check_status(status, body, headers)?;
    Ok(openai_list_response(body, provider)?)
}
