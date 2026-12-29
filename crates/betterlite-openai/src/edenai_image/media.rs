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
