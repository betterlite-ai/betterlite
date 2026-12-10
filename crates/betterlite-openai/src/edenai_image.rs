use betterlite_models::decisions::HiddenParams;
use secrecy::SecretString;
use serde_json::Value;
use thiserror::Error;

use crate::edenai_common::{
    CONTENT_TYPE, EdenAiEnv, JSON_CONTENT_TYPE, MissingApiKey, authorized_headers, endpoint_url,
    pick, reported_cost_from_bytes, set_response_cost, with_header,
};
use crate::image_generation::decode::decode_image_reply;
use crate::image_generation::reply::{ImageGenerationReply, ImageReplyError};
use crate::openai_base_config::{Headers, Object};

mod tests;

pub use crate::edenai_common::get_error_class;

const IMAGES_PATH: &str = "images/generations";
const MODEL: &str = "model";
const PROMPT: &str = "prompt";

// LiteLLM's _SUPPORTED_PARAMS, in the order its get_supported_openai_params returns
pub const SUPPORTED_PARAMS: [&str; 10] = [
    "background",
    "moderation",
    "n",
    "output_compression",
    "output_format",
    "quality",
    "response_format",
    "size",
    "style",
    "user",
];

#[derive(Debug, Error)]
pub enum EdenAiImageError {
    #[error(transparent)]
    MissingKey(#[from] MissingApiKey),
    #[error(transparent)]
    Reply(#[from] ImageReplyError),
}

// map_openai_params: the optional params overlaid with the supported request keys; the rest are dropped silently
#[must_use]
pub fn map_openai_params(non_default_params: &Object, optional_params: &Object) -> Object {
    let mut mapped = optional_params.clone();
    mapped.extend(pick(non_default_params, &SUPPORTED_PARAMS));
    mapped
}

pub struct PlanInput<'request> {
    pub model: &'request str,
    pub headers: &'request Headers,
    pub api_key: Option<&'request SecretString>,
    pub api_base: Option<&'request str>,
    pub env: &'request EdenAiEnv,
}

pub struct ImagePlan {
    pub url: String,
    pub headers: Headers,
}

// json_headers and Eden's image path in one step, so the caller only sends the plan
pub fn plan(input: &PlanInput<'_>) -> Result<ImagePlan, EdenAiImageError> {
    let authorized = authorized_headers(input.headers, input.api_key, input.model, input.env)?;
    let headers = with_header(&authorized, CONTENT_TYPE, JSON_CONTENT_TYPE);
    let url = endpoint_url(input.api_base, IMAGES_PATH, input.env);
    Ok(ImagePlan { url, headers })
}

// transform_image_generation_request: model and prompt first, then every optional param, a later key winning
#[must_use]
pub fn request_body(model: &str, prompt: &str, optional_params: &Object) -> Object {
    let mut body = Object::new();
    body.insert(MODEL.to_owned(), Value::String(model.to_owned()));
    body.insert(PROMPT.to_owned(), Value::String(prompt.to_owned()));
    body.extend(optional_params.clone());
    body
}

pub struct ImageReply {
    pub reply: ImageGenerationReply,
    pub hidden_params: HiddenParams,
}

// transform_image_generation_response: B004's image reply, then Eden's cost lifted into the hidden params
pub fn transform_response(
    body: &[u8],
    created_seconds: i64,
) -> Result<ImageReply, EdenAiImageError> {
    let reply = decode_image_reply(body, created_seconds)?;
    let mut hidden_params = HiddenParams::new();
    set_response_cost(&mut hidden_params, reported_cost_from_bytes(body));
    Ok(ImageReply {
        reply,
        hidden_params,
    })
}
