use std::error::Error;

use axum::Json;
use axum::http::StatusCode;
use axum::response::IntoResponse as _;
use betterlite_context::owned_parameter_names::owned_names;
use betterlite_core::agents::json::AgentJson;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_proxy::agent_endpoints::a2a_forwarding::jsonrpc_error;

use super::Invocation;
use super::error::{Halt, InvokeError};
use super::served::wire_method;

const INVALID_REQUEST: i64 = -32_600;
const PARAMS_KEY: &str = "params";
// id is the JSON-RPC id, and metadata is a field of the A2A request the completion bridge forwards
const KEPT_IN_PARAMS: [&str; 2] = ["id", "metadata"];

// The JSON-RPC call once the version check passed and the litellm params left params
pub struct RpcCall {
    // the method as the body named it, which decides the served version
    pub original_method: Option<String>,
    pub method: String,
    pub params: AgentJson,
}

// request.json() then the jsonrpc check; the id an error answer carries is the body's
pub fn read_call<Auth>(call: &mut Invocation, bytes: &[u8]) -> Result<RpcCall, Halt<Auth>>
where
    Auth: Error + 'static,
{
    let parsed: AgentJson = serde_json::from_slice(bytes).map_err(InvokeError::<Auth>::Body)?;
    let AgentJson::Object(body) = parsed else {
        return Err(Halt::Failed(InvokeError::NotObject));
    };
    call.body_id = body.get("id").cloned().unwrap_or(AgentJson::Null);
    call.data = body;
    if call.data.get("jsonrpc").and_then(AgentJson::as_str) != Some("2.0") {
        let message = "Invalid Request: jsonrpc must be '2.0'";
        let body = Json(jsonrpc_error(&call.body_id, INVALID_REQUEST, message));
        return Err(Halt::Answer(
            (StatusCode::BAD_REQUEST, body).into_response(),
        ));
    }
    let method = method_name::<Auth>(call.data.get("method"))?;
    let original_method = call
        .data
        .get("method")
        .and_then(AgentJson::as_str)
        .map(str::to_owned);
    lift_litellm_params(&mut call.data);
    let params = call
        .data
        .get(PARAMS_KEY)
        .cloned()
        .unwrap_or_else(|| AgentJson::Object(JsonMap::new()));
    Ok(RpcCall {
        original_method,
        method,
        params,
    })
}

// a value LiteLLM formats into a message or a model name: a string as it is, anything else as its JSON text
#[must_use]
pub fn json_label(value: &AgentJson) -> String {
    match value {
        AgentJson::String(text) => text.clone(),
        AgentJson::Null
        | AgentJson::Bool(_)
        | AgentJson::Number(_)
        | AgentJson::Array(_)
        | AgentJson::Object(_) => value.to_string(),
    }
}

// a PascalCase method takes its wire name; a missing one is named None in the not-found answer, as LiteLLM names it
fn method_name<Auth>(method: Option<&AgentJson>) -> Result<String, InvokeError<Auth>>
where
    Auth: Error + 'static,
{
    match method {
        Some(AgentJson::String(name)) => {
            Ok(wire_method(name).map_or_else(|| name.clone(), str::to_owned))
        }
        Some(AgentJson::Array(_)) => Err(InvokeError::MethodShape { kind: "array" }),
        Some(AgentJson::Object(_)) => Err(InvokeError::MethodShape { kind: "object" }),
        Some(scalar @ (AgentJson::Bool(_) | AgentJson::Number(_))) => Ok(scalar.to_string()),
        None | Some(AgentJson::Null) => Ok("None".to_owned()),
    }
}

// LiteLLM moves every litellm param a client put in params, guardrails for one, to the top of the body
fn lift_litellm_params(body: &mut JsonMap) {
    let Some(AgentJson::Object(params)) = body.get_mut(PARAMS_KEY) else {
        return;
    };
    let owned = owned_names();
    let names: Vec<String> = params
        .keys()
        .filter(|name| !KEPT_IN_PARAMS.contains(&name.as_str()) && owned.contains(*name))
        .cloned()
        .collect();
    let lifted: Vec<(String, AgentJson)> = names
        .into_iter()
        .filter_map(|name| params.remove(&name).map(|value| (name, value)))
        .collect();
    body.extend(lifted);
}
