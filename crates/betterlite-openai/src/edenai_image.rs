use betterlite_models::decisions::HiddenParams;
use serde_json::Value;
use thiserror::Error;

use crate::edenai_common::{
    CONTENT_TYPE, JSON_CONTENT_TYPE, MissingApiKey, authorized_headers, endpoint_url, pick,
    reported_cost_from_bytes, set_response_cost, with_header,
};
use crate::image_generation::decode::decode_image_reply;
use crate::image_generation::reply::{ImageGenerationReply, ImageReplyError};
use crate::openai_base_config::Object;

pub mod media;
mod tests;

use self::media::{MediaPlan, PlanInput};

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

#[must_use]
pub fn map_openai_params(non_default_params: &Object, optional_params: &Object) -> Object {
    let mut mapped = optional_params.clone();
    mapped.extend(pick(non_default_params, &SUPPORTED_PARAMS));
    mapped
}

pub fn plan(input: &PlanInput<'_>) -> Result<MediaPlan, EdenAiImageError> {
    let authorized = authorized_headers(input.headers, input.api_key, input.model, input.env)?;
    let headers = with_header(&authorized, CONTENT_TYPE, JSON_CONTENT_TYPE);
    let url = endpoint_url(input.api_base, "images/generations", input.env);
    Ok(MediaPlan { url, headers })
}

#[must_use]
pub fn request_body(model: &str, prompt: &str, optional_params: &Object) -> Object {
    let mut body = Object::new();
    body.insert("model".to_owned(), Value::String(model.to_owned()));
    body.insert("prompt".to_owned(), Value::String(prompt.to_owned()));
    body.extend(optional_params.clone());
    body
}

#[derive(Debug)]
pub struct ImageReply {
    pub reply: ImageGenerationReply,
    pub hidden_params: HiddenParams,
}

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
