use std::mem;
use std::sync::PoisonError;

use betterlite_logging::logging_state::LoggingState;
use betterlite_models::decisions::Json;
use betterlite_sdk::call_wrapper::state::LoggingHandle;

// the call details each provider attempt rewrites; every other key keeps the first value the request's object got, so a retry never moves first_api_call_start_time
const PER_ATTEMPT: [&str; 5] = [
    "additional_args",
    "api_call_start_time",
    "api_key",
    "input",
    "original_response",
];

// llm_http_handler logs pre_call and post_call on the request's own object; the provider call ran on its own state, so its details move over once it returns
pub(in crate::app::inference::router_calls) fn carry_call_details(
    handle: &LoggingHandle,
    provider: &mut LoggingState,
) {
    let mut held = handle.state.lock().unwrap_or_else(PoisonError::into_inner);
    // _pre_call writes the masked provider base onto the object's litellm_params, so an attempt that never reached it leaves the base alone
    let reached = provider.model_call_details.contains_key("additional_args");
    if reached && let Some(masked) = provider.litellm_params.get("api_base") {
        if let Some(Json::Object(params)) = held.model_call_details.get_mut("litellm_params") {
            params.insert(String::from("api_base"), masked.clone());
        }
        held.litellm_params
            .insert(String::from("api_base"), masked.clone());
    }
    for (name, value) in mem::take(&mut provider.model_call_details) {
        if PER_ATTEMPT.contains(&name.as_str()) || !held.model_call_details.contains_key(&name) {
            held.model_call_details.insert(name, value);
        }
    }
    if let Some(response) = provider.httpx_response.take() {
        held.httpx_response = Some(response);
    }
    if let Some(request) = provider.upstream_request.take() {
        held.upstream_request = Some(request);
    }
}
