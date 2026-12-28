use betterlite_http::proxy::UpstreamResponse;
use indexmap::IndexMap;
use rust_decimal::Decimal;
use secrecy::SecretString;
use serde_json::Value;
use thiserror::Error;

use crate::api::speech_provider_contract::{SpeechVoice, TextToSpeechRequestData};
use crate::edenai_common::{
    CONTENT_TYPE, EdenAiEnv, JSON_CONTENT_TYPE, MissingApiKey, authorized_headers, endpoint_url,
    reported_cost_from_headers, with_header,
};
use crate::files::records::BinaryContent;
use crate::openai_base_config::{Headers, Object};

mod tests;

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
) -> IndexMap<String, Value> {
    let mut body = IndexMap::new();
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
    let fields = request_body(model, input, voice, optional_params);
    TextToSpeechRequestData {
        dict_body: Some(fields.into_iter().collect()),
        ssml_body: None,
        headers: None,
    }
}

pub struct SpeechReply {
    pub content: BinaryContent,
    pub response_cost: Option<Decimal>,
}

impl SpeechReply {
    pub fn set_response_cost(&mut self) {
        let headers = self.content.headers.clone().into_iter().collect();
        self.response_cost = reported_cost_from_headers(&headers);
    }
}

#[must_use]
pub fn transform_response(raw: UpstreamResponse) -> SpeechReply {
    let content = BinaryContent::from_response(raw);
    let mut reply = SpeechReply {
        content,
        response_cost: None,
    };
    reply.set_response_cost();
    reply
}
