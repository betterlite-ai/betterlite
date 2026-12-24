use std::time::Duration;

use betterlite_a2a::version_convert::JsonObject;
use betterlite_core::agents::json::AgentJson;
use betterlite_http::proxy::outbound::{OutboundRequest, RequestBody};
use betterlite_http::proxy::{ProxiedClient, UpstreamResponse};
use http::Method;
use http::header::{CONTENT_TYPE, HeaderMap, HeaderName, HeaderValue};
use url::Url;

use super::error::ForwardingError;

// LiteLLM builds its A2A client with timeout 60.0
const FORWARD_DEADLINE: Duration = Duration::from_mins(1);
const ERROR_KEY: &str = "error";

// LiteLLM's client follows redirects, so this one does too, with each hop checked
pub async fn forward_jsonrpc(
    client: &ProxiedClient,
    agent_url: &str,
    body: &AgentJson,
    extra_headers: Option<&[(String, String)]>,
) -> Result<JsonObject, ForwardingError> {
    let request = OutboundRequest {
        method: Method::POST,
        url: Url::parse(agent_url).map_err(ForwardingError::AgentUrl)?,
        query: Vec::new(),
        headers: jsonrpc_headers(extra_headers.unwrap_or_default())?,
        body: RequestBody::Json(body.to_string().into_bytes()),
        deadline: FORWARD_DEADLINE,
    };
    let response = client
        .send_following(request)
        .await
        .map_err(ForwardingError::Send)?
        .buffered(client.limits.body_bytes)
        .await
        .map_err(ForwardingError::Send)?;
    jsonrpc_answer(&response)
}

// header names compare without case, so an extra content-type replaces the JSON one
fn jsonrpc_headers(extra_headers: &[(String, String)]) -> Result<HeaderMap, ForwardingError> {
    let mut headers = HeaderMap::new();
    headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    for (name, value) in extra_headers {
        let header_name =
            HeaderName::try_from(name.as_str()).map_err(|source| ForwardingError::HeaderName {
                name: name.clone(),
                source,
            })?;
        let header_value = HeaderValue::try_from(value.as_str()).map_err(|source| {
            ForwardingError::HeaderValue {
                name: name.clone(),
                source,
            }
        })?;
        headers.insert(header_name, header_value);
    }
    Ok(headers)
}

// a JSON-RPC error object is the agent's answer whatever the status; anything else on a failed status is the status
fn jsonrpc_answer(response: &UpstreamResponse) -> Result<JsonObject, ForwardingError> {
    let success = (200..300).contains(&response.status);
    match serde_json::from_slice::<JsonObject>(&response.body) {
        Ok(object) if success || object.contains_key(ERROR_KEY) => Ok(object),
        Err(source) if success => Err(ForwardingError::Body(source)),
        Ok(_) | Err(_) => Err(ForwardingError::Status {
            status: response.status,
        }),
    }
}
