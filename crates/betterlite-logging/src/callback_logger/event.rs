use std::sync::Arc;

use betterlite_models::decisions::Json;
use betterlite_models::prompt_contracts::StandardCallbackDynamicParams;
use indexmap::IndexMap;

use crate::fields::payload::StandardLoggingPayload;

// the fingerprint ties the body to the guardrail history that produced it, so a stale snapshot is dropped
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GuardrailRequestSnapshot {
    pub body: IndexMap<String, Json>,
    pub fingerprint: String,
}

// LiteLLM's kwargs["model_call_details"] and response_obj for the async success callback, kept apart from
// LoggerEvent so a logger that needs them opts in and every existing sync path stays as it was
#[derive(Clone, Debug)]
pub struct SuccessCall {
    pub call_details: IndexMap<String, Json>,
    pub response: Json,
    pub message_logging_redacted: bool,
}

#[derive(Clone, Debug)]
pub struct LoggerEvent {
    pub payload: Arc<StandardLoggingPayload>,
    pub dynamic_params: Arc<StandardCallbackDynamicParams>,
    pub litellm_metadata: Arc<IndexMap<String, Json>>,
    pub stream: bool,
    pub guardrail_snapshot: Option<Arc<GuardrailRequestSnapshot>>,
}
