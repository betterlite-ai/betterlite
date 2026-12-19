use betterlite_models::decisions::Json;

use crate::call_setup::RequestMap;
use crate::completion_request::call::{PreparedCall, PreparedCompletion};

pub mod convert;
pub mod error;
pub mod execution;
mod outcome;
pub mod responses_ports;
pub mod runner;
mod runner_support;
pub mod service;
mod service_ports;
mod transport;

mod tests;

// The keys the plan reads as its own fields; everything else travels as provider parameters.
const STRUCTURAL_KEYS: [&str; 7] = [
    "model",
    "messages",
    "stream",
    "tools",
    "mock_tool_calls",
    "_skip_mcp_handler",
    "_skip_responses_api_bridge",
];

pub(crate) fn enrich_prepared(
    prepared: PreparedCompletion,
    request: &RequestMap,
) -> PreparedCompletion {
    let PreparedCompletion::McpLoop(mut call) = prepared else {
        return prepared;
    };
    enrich_call(&mut call, request);
    PreparedCompletion::McpLoop(call)
}

// B5655 stops before the router steps, so the request's stream flag and provider options arrive here.
fn enrich_call(call: &mut PreparedCall, request: &RequestMap) {
    call.stream = matches!(request.get("stream"), Some(Json::Bool(true)));
    for (name, value) in request {
        if !STRUCTURAL_KEYS.contains(&name.as_str()) && !call.kwargs.contains_key(name) {
            call.kwargs.insert(name.clone(), value.clone());
        }
    }
}
