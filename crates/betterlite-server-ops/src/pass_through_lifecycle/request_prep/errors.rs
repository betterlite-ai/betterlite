use std::time::TryFromFloatSecsError;

use betterlite_core::api::request_body::RequestBodyError;
use betterlite_http::proxy::pool::PoolError;
use betterlite_http::proxy::transport_error::TransportError;
use betterlite_logging::dynamic_callbacks::error::DynamicCallbackError;
use betterlite_logging::logging_pre_post::error::PrePostError;
use betterlite_logging::logging_state::LoggingStateError;
use betterlite_logging::private_json::error::PrivateJsonError;
use betterlite_redact::error::RedactionError;
use http::header::{InvalidHeaderName, InvalidHeaderValue};
use thiserror::Error;
use url::ParseError;

use super::types::FailureContext;
use betterlite_server_guardrails::guardrails::callback_caps::errors::ProxyHookError;
use betterlite_server_passthrough::passthrough::non_streaming::NonStreamingError;
use betterlite_server_passthrough::passthrough::request_context::PassThroughContextError;

#[derive(Debug, Error)]
pub enum PassThroughError {
    #[error("step 1: the pass-through target URL could not be parsed")]
    Url { source: ParseError },
    #[error("the pass-through hook failed")]
    Hook { source: HookError },
    // the typed exception a hook raised, which the handler reports as its own failure cause
    #[error("the pass-through hook raised an exception")]
    HookRaised { source: ProxyHookError },
    #[error("the pass-through request body could not be prepared")]
    Body { source: BodyFailure },
    #[error("the upstream pass-through request failed")]
    Upstream { source: UpstreamFailure },
    #[error("the pass-through logging object could not be prepared")]
    Logging { source: LoggingFailure },
}

#[derive(Debug, Error)]
#[error("{message}")]
pub struct HookError {
    pub message: String,
}

#[derive(Debug, Error)]
pub enum BodyFailure {
    #[error("the request body could not be read as a JSON object")]
    Decode { source: RequestBodyError },
    #[error("the request body metadata field is not a JSON object")]
    MetadataNotObject,
    #[error("the multipart request body was not decoded")]
    MissingForm,
    #[error("the request body stream field is not a boolean")]
    StreamNotBoolean,
}

#[derive(Debug, Error)]
pub enum UpstreamFailure {
    #[error("the upstream client could not be taken from the pool")]
    Pool { source: PoolError },
    #[error("the upstream request could not be sent")]
    Transport { source: TransportError },
    #[error("the upstream request could not be built")]
    NonStreaming { source: NonStreamingError },
    #[error("the resolved timeout of {seconds} seconds is not a usable duration")]
    Timeout {
        seconds: f64,
        source: TryFromFloatSecsError,
    },
    #[error("the upstream header name {header} is not valid")]
    HeaderName {
        header: String,
        source: InvalidHeaderName,
    },
    #[error("the upstream header value for {header} is not valid")]
    HeaderValue {
        header: String,
        source: InvalidHeaderValue,
    },
    #[error("the upstream request body could not be encoded as JSON")]
    Encode { source: serde_json::Error },
}

#[derive(Debug, Error)]
pub enum LoggingFailure {
    #[error("a pass-through logging value could not be encoded")]
    Encode { source: serde_json::Error },
    #[error("the message handed to the logging object could not be serialized")]
    Dump { source: PrivateJsonError },
    #[error("the pass-through request context could not be prepared for logging")]
    Context { source: PassThroughContextError },
    #[error("the logging state could not be updated")]
    State { source: LoggingStateError },
    #[error("the pre-call log could not be recorded")]
    PreCall { source: PrePostError },
    #[error("the logging redactor could not be built")]
    Redactor { source: RedactionError },
    // boxed, since the registry error it may carry would grow every PassThroughError past result_large_err's limit
    #[error("the team's callback variables could not be read into the logging object")]
    CallbackParams { source: Box<DynamicCallbackError> },
}

// the context is boxed to keep the error under result_large_err's 128-byte limit
#[derive(Debug, Error)]
#[error("{error}")]
pub struct PrepareFailure {
    #[source]
    pub error: PassThroughError,
    pub context: Box<FailureContext>,
}
