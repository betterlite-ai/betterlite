use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use axum::http::HeaderMap;
use betterlite_config::sections::settings::JsonValue;
use betterlite_error::proxy_exception::ProxyException;
use betterlite_guardrails::guardrail_base::failure::ModifyResponseFailure;
use betterlite_logging::logging_state::LoggingState;
use betterlite_openai::openai_base_config::Object as JsonMap;

use super::key::MessagesKey;

// The exception behind a failure, as post_call_failure_hook sees it
#[derive(Debug, thiserror::Error)]
pub enum FailureException<'failure> {
    #[error("{}", .0.message)]
    ModifyResponse(&'failure ModifyResponseFailure),
    #[error("{}", .0.message)]
    Proxy(&'failure ProxyException),
    #[error("{status}: {detail}")]
    Http {
        status: u16,
        detail: &'failure JsonValue,
    },
    #[error("{class}: {message}")]
    Stream {
        class: &'failure str,
        status: Option<u16>,
        message: &'failure str,
    },
    #[error("{message}")]
    Other { message: &'failure str },
}

// LiteLLM's ProxyLogging raises these through its hooks; the route maps each one to its answer
#[derive(Debug, thiserror::Error)]
pub enum HookError {
    #[error("{}", .0.message)]
    ModifyResponse(Box<ModifyResponseFailure>),
    #[error("{0}")]
    Proxy(Box<ProxyException>),
    #[error("{status}: {detail}")]
    Http { status: u16, detail: JsonValue },
    #[error("{message}")]
    Other { message: String },
}

pub struct DuringCall<'call> {
    pub key: &'call MessagesKey,
    // LiteLLM hands its hooks self.data, so what a hook writes there reaches the headers and the answer
    pub data: &'call mut JsonMap,
    pub route_type: &'call str,
}

pub struct SuccessfulCall<'call> {
    pub key: &'call MessagesKey,
    pub data: &'call mut JsonMap,
    pub route_type: &'call str,
    pub body: JsonMap,
}

pub struct FailedCall<'call> {
    pub key: &'call MessagesKey,
    pub data: &'call JsonMap,
    pub exception: FailureException<'call>,
    // the logging object the request data still holds, so the proxy-only log stays on it; None before the pre-call built one
    pub logging: Option<Arc<Mutex<LoggingState>>>,
}

// The slice of LiteLLM's ProxyLogging this route calls; B8399 swaps its ProxyLogging in later
#[async_trait]
pub trait MessagesHooks: Send + Sync {
    fn prepare_stream(&self, _state: &mut LoggingState) {}

    async fn during_call_hook(&self, call: DuringCall<'_>) -> Result<(), HookError>;

    fn update_request_status(&self, call_id: &str, status: &str);

    async fn post_call_success_hook(&self, call: SuccessfulCall<'_>) -> Result<JsonMap, HookError>;

    // ast-grep-ignore: no-long-names - LiteLLM's hook name
    async fn post_call_response_headers_hook(
        &self,
        key: &MessagesKey,
        data: &JsonMap,
        body: Option<&JsonMap>,
        request_headers: &HeaderMap,
    ) -> Result<Option<HeaderMap>, HookError>;

    async fn post_call_failure_hook(&self, call: FailedCall<'_>) -> Result<(), HookError>;
}

#[derive(Debug, Clone, Copy, Default)]
pub struct PassThroughHooks;

#[async_trait]
impl MessagesHooks for PassThroughHooks {
    async fn during_call_hook(&self, _call: DuringCall<'_>) -> Result<(), HookError> {
        Ok(())
    }

    fn update_request_status(&self, _call_id: &str, _status: &str) {}

    async fn post_call_success_hook(&self, call: SuccessfulCall<'_>) -> Result<JsonMap, HookError> {
        Ok(call.body)
    }

    // ast-grep-ignore: no-long-names - LiteLLM's hook name
    async fn post_call_response_headers_hook(
        &self,
        _key: &MessagesKey,
        _data: &JsonMap,
        _body: Option<&JsonMap>,
        _request_headers: &HeaderMap,
    ) -> Result<Option<HeaderMap>, HookError> {
        Ok(None)
    }

    async fn post_call_failure_hook(&self, _call: FailedCall<'_>) -> Result<(), HookError> {
        Ok(())
    }
}
