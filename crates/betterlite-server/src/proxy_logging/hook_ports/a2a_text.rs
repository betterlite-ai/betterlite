use betterlite_a2a::a2a_text::{A2aResponse, extract_text_from_a2a_response};
use betterlite_models::model_registration::JsonObject;
use betterlite_server_guardrails::guardrail_dispatch::hook_errors::convert;

use crate::guardrails::callback_caps::errors::ProxyHookError;
use crate::guardrails::post_call_hooks::chunk::A2aText;

// the max_depth default of common_utils' extract_text_from_a2a_response, which the streaming hook calls without one
const A2A_MAX_DEPTH: usize = 10;

pub struct A2aResponseText;

impl A2aText for A2aResponseText {
    fn extract_text(&self, response: &JsonObject) -> Result<String, ProxyHookError> {
        let parsed: A2aResponse = convert(response)?;
        extract_text_from_a2a_response(&parsed, A2A_MAX_DEPTH).map_err(|error| {
            ProxyHookError::Http {
                status: 500,
                detail: error.to_string(),
            }
        })
    }
}
