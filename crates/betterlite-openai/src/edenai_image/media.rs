use secrecy::SecretString;

use crate::edenai_common::EdenAiEnv;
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

// exception_type raises litellm.Timeout on these phrases first, and a 422 BadRequestError without a response answers 400
const TIMEOUT_PHRASES: [&str; 4] = [
    "Request Timeout Error",
    "Request timed out",
    "Timed out generating response",
    "The read operation timed out",
];

#[must_use]
pub fn embedded_error_status(status: u16, message: &str) -> u16 {
    if TIMEOUT_PHRASES.iter().any(|phrase| message.contains(phrase)) {
        408
    } else if status == 422 {
        400
    } else {
        status
    }
}
