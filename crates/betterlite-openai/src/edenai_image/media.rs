use betterlite_error::envelope::WireField;
use betterlite_error::openai::{OpenaiExceptionInput, map_openai_exception};
use secrecy::SecretString;

use crate::edenai_common::{EdenAiEnv, PROVIDER};
use crate::openai_base_config::Headers;

pub struct PlanInput<'request> {
    pub model: &'request str,
    pub headers: &'request Headers,
    pub api_key: Option<&'request SecretString>,
    pub api_base: Option<&'request str>,
    pub env: &'request EdenAiEnv,
}

pub struct MediaPlan {
    pub url: String,
    pub headers: Headers,
}

// exception_type raises litellm.Timeout on these phrases before _map_openai_exception runs
const TIMEOUT_PHRASES: [&str; 4] = [
    "Request Timeout Error",
    "Request timed out",
    "Timed out generating response",
    "The read operation timed out",
];

// convert_dict_to_response raises a bare Exception with no response: the class answers its default status and type, so a 422 BadRequestError is 400
#[must_use]
pub fn embedded_error_status(status: u16, message: &str) -> (u16, WireField) {
    if TIMEOUT_PHRASES.iter().any(|text| message.contains(text)) {
        return (408, WireField::Null);
    }
    let class = map_openai_exception(&OpenaiExceptionInput {
        model: String::new(),
        custom_llm_provider: PROVIDER.to_owned(),
        error_str: message.to_owned(),
        status_code: Some(status),
        status_code_is_synthesized: true,
        message: Some(message.to_owned()),
        body: None,
    });
    let metadata = class.metadata();
    let mapped = match metadata.status_code {
        422 => 400,
        other => other,
    };
    (mapped, metadata.error_type)
}
