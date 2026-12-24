use std::error::Error;

use betterlite_http::proxy::transport_error::TransportError;
use betterlite_http::user_url::error::UserUrlError;
use http::header::{InvalidHeaderName, InvalidHeaderValue};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum ForwardingError {
    #[error("Agent '{agent_id}' requires x-litellm-trace-id header on all inbound requests.")]
    TraceIdRequired { agent_id: String },
    #[error("litellm_params.require_trace_id_on_calls_to_agent must be a boolean")]
    TraceIdFlag,
    #[error("Push notification URL must use HTTPS")]
    PushUrlScheme,
    #[error(transparent)]
    PushUrl(#[from] UserUrlError),
    #[error("the A2A agent URL is not a valid URL")]
    AgentUrl(#[source] url::ParseError),
    #[error("the extra header name {name:?} is not a valid header name")]
    HeaderName {
        name: String,
        #[source]
        source: InvalidHeaderName,
    },
    #[error("the extra header {name} holds a character a header cannot carry")]
    HeaderValue {
        name: String,
        #[source]
        source: InvalidHeaderValue,
    },
    #[error("the A2A agent could not be reached")]
    Send(#[source] TransportError),
    #[error("the A2A agent answered with status {status}")]
    Status { status: u16 },
    #[error("the A2A agent's answer is not a JSON object")]
    Body(#[source] serde_json::Error),
}

#[derive(Debug, Error)]
pub enum BackendAuthError<AppFailure, HopFailure>
where
    AppFailure: Error + Send + Sync + 'static,
    HopFailure: Error + Send + Sync + 'static,
{
    #[error("the Databricks App OAuth header could not be resolved")]
    Databricks {
        #[source]
        source: AppFailure,
    },
    #[error("the A2A hop auth header could not be resolved")]
    Hop {
        #[source]
        source: HopFailure,
    },
}
