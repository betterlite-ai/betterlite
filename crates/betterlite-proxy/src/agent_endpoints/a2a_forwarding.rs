pub mod backend_auth;
pub mod error;
pub mod forward;
pub mod headers;

mod tests;

use betterlite_core::agents::AgentResponse;
use betterlite_core::agents::json::AgentJson;
use betterlite_http::user_url::error::UserUrlError;
use betterlite_http::user_url::split::urlparse;
use betterlite_http::user_url::validate::{Resolve, UrlValidator};
use serde::Serialize;

use self::error::ForwardingError;

const JSONRPC_VERSION: &str = "2.0";
const REQUIRE_TRACE_ID: &str = "require_trace_id_on_calls_to_agent";
const PUSH_URL_SCHEME: &str = "https";

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct JsonRpcError {
    pub code: i64,
    pub message: String,
}

// the caller picks the HTTP status, 400 where LiteLLM keeps its default
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct JsonRpcErrorBody {
    pub jsonrpc: &'static str,
    pub id: AgentJson,
    pub error: JsonRpcError,
}

#[must_use]
pub fn jsonrpc_error(request_id: &AgentJson, code: i64, message: &str) -> JsonRpcErrorBody {
    JsonRpcErrorBody {
        jsonrpc: JSONRPC_VERSION,
        id: request_id.clone(),
        error: JsonRpcError {
            code,
            message: message.to_owned(),
        },
    }
}

// chain_id is what get_chain_id_from_headers read off the inbound request; the caller answers a failure with 400
pub fn enforce_inbound_trace_id(
    agent: &AgentResponse,
    chain_id: Option<&str>,
) -> Result<(), ForwardingError> {
    let flag = agent
        .litellm_params
        .as_ref()
        .and_then(|params| params.get(REQUIRE_TRACE_ID));
    let required = match flag {
        None | Some(AgentJson::Null) => false,
        Some(AgentJson::Bool(value)) => *value,
        Some(
            AgentJson::Number(_)
            | AgentJson::String(_)
            | AgentJson::Array(_)
            | AgentJson::Object(_),
        ) => return Err(ForwardingError::TraceIdFlag),
    };
    if required && chain_id.is_none_or(str::is_empty) {
        return Err(ForwardingError::TraceIdRequired {
            agent_id: agent.agent_id.clone(),
        });
    }
    Ok(())
}

// urlparse lowercases the scheme, so HTTPS:// passes; both failures answer 400 with the error text as the detail
pub async fn validate_push_url<R>(
    validator: &UrlValidator<R>,
    url: &str,
) -> Result<(), ForwardingError>
where
    R: Resolve,
{
    let parsed = urlparse(url, "").map_err(UserUrlError::from)?;
    if parsed.scheme != PUSH_URL_SCHEME {
        return Err(ForwardingError::PushUrlScheme);
    }
    validator.validate_url(url).await?;
    Ok(())
}
