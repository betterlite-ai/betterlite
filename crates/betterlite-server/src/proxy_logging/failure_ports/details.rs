use std::str::FromStr as _;

use betterlite_config::sections::settings::JsonValue;
use betterlite_logging::logging_state::LoggingState;
use betterlite_models::decisions::Json;
use rust_decimal::Decimal;

use super::json::text;
use crate::failure_hook::lift::{ModelCallDetails, NO_UPSTREAM_LLM_CALL_KEY};

// a key LiteLLM stores as None reads as absent, as its `is not None` checks do
fn present(value: Option<&Json>) -> Option<JsonValue> {
    let stored = value.filter(|found| **found != Json::Null)?;
    serde_json::to_value(stored)
        .inspect_err(|error| tracing::debug!(%error, "a logged call detail is not JSON"))
        .ok()
}

fn cost(value: Option<&Json>) -> Option<Decimal> {
    let Some(Json::Number(number)) = value else {
        return None;
    };
    let digits = number.to_string();
    Decimal::from_str(&digits)
        .or_else(|_plain| Decimal::from_scientific(&digits))
        .inspect_err(|error| tracing::debug!(%error, "the logged response cost is not a decimal"))
        .ok()
}

// the model_call_details keys _failure_fields_to_lift and _reached_deployment read off the logging object
#[must_use]
pub fn model_call_details(state: &LoggingState) -> ModelCallDetails {
    let details = &state.model_call_details;
    ModelCallDetails {
        start_time: present(details.get("start_time")),
        first_api_call_start_time: present(details.get("first_api_call_start_time")),
        call_type: text(details.get("call_type")),
        combined_usage_object: present(details.get("combined_usage_object")),
        response_cost: cost(details.get("response_cost")),
        standard_logging_object: present(details.get("standard_logging_object")),
        model: text(details.get("model")),
        messages: present(details.get("messages")).and_then(|found| found.as_array().cloned()),
        optional_params: present(details.get("optional_params"))
            .and_then(|found| found.as_object().cloned()),
        no_upstream_llm_call: details.get(NO_UPSTREAM_LLM_CALL_KEY) == Some(&Json::Bool(true)),
        cache_hit: details.get("cache_hit") == Some(&Json::Bool(true)),
    }
}
