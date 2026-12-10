use secrecy::SecretString;
use serde_json::{Map, Value};
use thiserror::Error;

use crate::api::speech_provider_contract::{SpeechVoice, TextToSpeechRequestData};
use crate::edenai_common::{
    CONTENT_TYPE, EdenAiEnv, JSON_CONTENT_TYPE, MissingApiKey, RESPONSE_COST_HEADER,
    authorized_headers, endpoint_url, insert_response_cost, reported_cost_from_headers,
    with_header,
};
use crate::openai_base_config::{Headers, Object};
use crate::speech::result::SpeechResponse;

mod tests;

pub use crate::edenai_common::get_error_class;

const INPUT: &str = "input";
const MODEL: &str = "model";
const SPEECH_PATH: &str = "audio/speech";
const VOICE: &str = "voice";

// LiteLLM's _SUPPORTED_PARAMS, in the order its get_supported_openai_params returns
pub const SUPPORTED_PARAMS: [&str; 4] = ["voice", "response_format", "speed", "instructions"];

#[derive(Debug, Error)]
pub enum EdenAiSpeechError {
    #[error(transparent)]
    MissingKey(#[from] MissingApiKey),
}

// map_openai_params: the voice only when it is a string, and the optional params pass through unfiltered
#[must_use]
pub fn map_openai_params(
    voice: Option<&SpeechVoice>,
    optional_params: &Object,
) -> (Option<String>, Object) {
    let chosen = match voice {
        Some(SpeechVoice::Name(text)) => Some(text.clone()),
        Some(SpeechVoice::Options(_fields)) | None => None,
    };
    (chosen, optional_params.clone())
}

pub struct PlanInput<'request> {
    pub model: &'request str,
    pub headers: &'request Headers,
    pub api_key: Option<&'request SecretString>,
    pub api_base: Option<&'request str>,
    pub env: &'request EdenAiEnv,
}

pub struct SpeechPlan {
    pub url: String,
    pub headers: Headers,
}

// json_headers and Eden's speech path in one step, so the caller only sends the plan
pub fn plan(input: &PlanInput<'_>) -> Result<SpeechPlan, EdenAiSpeechError> {
    let authorized = authorized_headers(input.headers, input.api_key, input.model, input.env)?;
    let headers = with_header(&authorized, CONTENT_TYPE, JSON_CONTENT_TYPE);
    let url = endpoint_url(input.api_base, SPEECH_PATH, input.env);
    Ok(SpeechPlan { url, headers })
}

// transform_text_to_speech_request: model, input, voice, then every non-null optional param, a later key winning
#[must_use]
pub fn request_body(
    model: &str,
    input: &str,
    voice: Option<&str>,
    optional_params: &Object,
) -> Object {
    let mut body = Object::new();
    body.insert(MODEL.to_owned(), Value::String(model.to_owned()));
    body.insert(INPUT.to_owned(), Value::String(input.to_owned()));
    if let Some(name) = voice {
        body.insert(VOICE.to_owned(), Value::String(name.to_owned()));
    }
    for (name, value) in optional_params {
        if !value.is_null() {
            body.insert(name.clone(), value.clone());
        }
    }
    body
}

#[must_use]
pub fn transform_request(
    model: &str,
    input: &str,
    voice: Option<&str>,
    optional_params: &Object,
) -> TextToSpeechRequestData {
    TextToSpeechRequestData {
        dict_body: Some(request_body(model, input, voice, optional_params)),
        ssml_body: None,
        headers: None,
    }
}

// HttpxBinaryResponseContent.set_response_cost: the header's cost replaces the stored one, and no header clears it
pub fn apply_response_cost(response: &mut SpeechResponse, headers: &Headers) {
    response.additional_headers.remove(RESPONSE_COST_HEADER);
    insert_response_cost(
        &mut response.additional_headers,
        reported_cost_from_headers(headers),
    );
}
