use std::sync::Arc;

use betterlite_models::decisions::Json;
use betterlite_models::prompt_contracts::StandardCallbackDynamicParams;
use http::HeaderMap;
use indexmap::IndexMap;
use url::Url;

use crate::fields::payload::StandardLoggingPayload;

// the fingerprint ties the body to the guardrail history that produced it, so a stale snapshot is dropped
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GuardrailRequestSnapshot {
    pub body: IndexMap<String, Json>,
    pub fingerprint: String,
}

// the outbound provider request; no Debug, since its headers and body carry credentials
#[derive(Clone)]
pub struct UpstreamRequest {
    pub url: Url,
    pub headers: HeaderMap,
    pub body: Vec<u8>,
}

// the request paired with the upstream response status, complete only when the state held both
#[derive(Clone)]
pub struct UpstreamExchange {
    pub request: UpstreamRequest,
    pub status_code: u16,
}

// LiteLLM's kwargs["model_call_details"] and response_obj, apart from LoggerEvent; no Debug, since the details can carry the provider api_key
#[derive(Clone)]
pub struct SuccessCall {
    pub call_details: IndexMap<String, Json>,
    pub response: Json,
    pub message_logging_redacted: bool,
    pub upstream: Option<Arc<UpstreamExchange>>,
}

#[derive(Clone, Debug)]
pub struct LoggerEvent {
    pub payload: Arc<StandardLoggingPayload>,
    pub dynamic_params: Arc<StandardCallbackDynamicParams>,
    pub litellm_metadata: Arc<IndexMap<String, Json>>,
    pub stream: bool,
    pub guardrail_snapshot: Option<Arc<GuardrailRequestSnapshot>>,
}
