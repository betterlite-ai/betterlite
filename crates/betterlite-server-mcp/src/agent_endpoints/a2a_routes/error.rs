use std::error::Error;

use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse as _, Response};
use betterlite_auth::agent_access::error::AgentAccessError;
use betterlite_auth::agent_caller::error::AgentCallerError;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_core::agents::json::AgentJson;
use betterlite_core::agents::provider::AgentProviderError;
use betterlite_error::envelope::DetailBody;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_proxy::agent_endpoints::a2a_forwarding::error::ForwardingError;
use betterlite_proxy::agent_endpoints::a2a_forwarding::jsonrpc_error;
use betterlite_proxy::agent_endpoints::a2a_stream::framing::{INTERNAL_ERROR, INVALID_PARAMS};
use betterlite_server_management::pre_call::failure::PreCallFailure;
use thiserror::Error;

use super::ports::{FailureHook, PortFailure};

#[derive(Debug, Error)]
pub enum InvokeError<Auth>
where
    Auth: Error + 'static,
{
    // an HTTPException the route raises itself, such as the 403 for a denied agent
    #[error("{detail}")]
    Http { status: u16, detail: String },
    #[error(transparent)]
    Port(#[from] PortFailure),
    #[error(transparent)]
    Access(AgentAccessError),
    #[error(transparent)]
    PreCall(PreCallFailure),
    #[error("the A2A request body could not be read")]
    Read(#[source] axum::Error),
    #[error(transparent)]
    Body(serde_json::Error),
    #[error("the A2A request body is not a JSON object")]
    NotObject,
    // a list or object method cannot key the PascalCase table, and LiteLLM fails there with an unexpected error
    #[error("the A2A method is a JSON {kind}, not a method name")]
    MethodShape { kind: &'static str },
    #[error("the A2A request metadata is not a JSON object")]
    Metadata,
    #[error("the agent's {field} could not be read as JSON")]
    Stored {
        field: &'static str,
        #[source]
        source: serde_json::Error,
    },
    #[error("the A2A request data could not be converted")]
    Data(#[source] serde_json::Error),
    #[error(transparent)]
    Caller(#[from] AgentCallerError),
    #[error(transparent)]
    Forwarding(ForwardingError),
    #[error(transparent)]
    Response(#[from] AgentProviderError),
    #[error(transparent)]
    BackendAuth(Auth),
}

// How a stage stops early: with an answer LiteLLM returns from inside its try block, or with an error its except branches take
pub enum Halt<Auth>
where
    Auth: Error + 'static,
{
    Answer(Box<Response>),
    Failed(InvokeError<Auth>),
}

impl<Auth> From<InvokeError<Auth>> for Halt<Auth>
where
    Auth: Error + 'static,
{
    fn from(error: InvokeError<Auth>) -> Self {
        Self::Failed(error)
    }
}

impl<Auth> From<PortFailure> for Halt<Auth>
where
    Auth: Error + 'static,
{
    fn from(failure: PortFailure) -> Self {
        Self::Failed(InvokeError::Port(failure))
    }
}

impl<Auth> InvokeError<Auth>
where
    Auth: Error + 'static,
{
    // the HTTPExceptions LiteLLM re-raises past the failure hook as {"detail": ...}; the 429 keeps its headers
    pub fn into_http(self) -> Result<Response, Self> {
        let (status, detail) = match self {
            Self::Http { status, detail } => (status, AgentJson::String(detail)),
            Self::Port(PortFailure::Http { status, detail })
            | Self::PreCall(PreCallFailure::Http { status, detail }) => (status, detail),
            Self::PreCall(PreCallFailure::RateLimited(limited)) => {
                return Ok((*limited).into_response());
            }
            Self::Access(error) => (error.status(), AgentJson::String(error.to_string())),
            Self::Forwarding(error) => (400, forwarding_detail(error).map_err(Self::Forwarding)?),
            other @ (Self::Port(PortFailure::BadRequest { .. } | PortFailure::Failed { .. })
            | Self::PreCall(PreCallFailure::Proxy(_))
            | Self::Read(_)
            | Self::Body(_)
            | Self::NotObject
            | Self::MethodShape { .. }
            | Self::Metadata
            | Self::Stored { .. }
            | Self::Data(_)
            | Self::Caller(_)
            | Self::Response(_)
            | Self::BackendAuth(_)) => return Err(other),
        };
        let code = StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
        Ok((code, Json(DetailBody { detail })).into_response())
    }
}

// the trace id and push URL checks raise HTTPException 400; a failed forward is an unexpected error
fn forwarding_detail(error: ForwardingError) -> Result<AgentJson, ForwardingError> {
    match error {
        ForwardingError::TraceIdRequired { .. }
        | ForwardingError::TraceIdFlag
        | ForwardingError::PushUrlScheme
        | ForwardingError::PushUrl(_) => Ok(AgentJson::String(error.to_string())),
        other @ (ForwardingError::AgentUrl(_)
        | ForwardingError::HeaderName { .. }
        | ForwardingError::HeaderValue { .. }
        | ForwardingError::Send(_)
        | ForwardingError::Status { .. }
        | ForwardingError::Body(_)) => Err(other),
    }
}

// invoke_agent_a2a's except branches; both JSON-RPC answers carry the body's id, null when it never parsed
pub async fn failure_response<Auth>(
    hook: &dyn FailureHook,
    key: &UserAPIKeyAuth,
    request_data: &mut JsonMap,
    body_id: &AgentJson,
    error: InvokeError<Auth>,
) -> Response
where
    Auth: Error + Send + Sync + 'static,
{
    let unanswered = match error.into_http() {
        Ok(answer) => return answer,
        Err(unexpected) => unexpected,
    };
    tracing::error!("Error invoking agent: {unanswered}");
    hook.post_call_failure(key, request_data, &unanswered).await;
    if let InvokeError::Port(PortFailure::BadRequest { message }) = &unanswered {
        let body = Json(jsonrpc_error(body_id, INVALID_PARAMS, message));
        return (StatusCode::BAD_REQUEST, body).into_response();
    }
    let message = format!("Internal error: {unanswered}");
    let body = Json(jsonrpc_error(body_id, INTERNAL_ERROR, &message));
    (StatusCode::INTERNAL_SERVER_ERROR, body).into_response()
}
