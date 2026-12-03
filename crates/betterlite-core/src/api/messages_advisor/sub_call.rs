use std::sync::{Arc, Mutex, Weak};

use async_trait::async_trait;
use betterlite_models::decisions::Json;
use indexmap::IndexMap;
use secrecy::SecretString;
use serde::Serialize;

use super::super::messages_native_execute::error::MessagesExecuteError;

// uuid.uuid4, injected so a request id is not read from the environment.
pub type AdvisorRequestIds = Arc<dyn Fn() -> String + Send + Sync>;

// The arguments one litellm.messages.anthropic_messages call receives from the advisor loop.
#[derive(Serialize)]
pub struct AdvisorSubCall<'call> {
    pub model: &'call str,
    pub messages: &'call [Json],
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tools: Option<&'call [Json]>,
    pub stream: bool,
    pub max_tokens: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub custom_llm_provider: Option<&'call str>,
    // The protected key stays out of the derived wire form; the transport writes it at its edge.
    #[serde(skip)]
    pub api_key: Option<&'call SecretString>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub api_base: Option<&'call str>,
    pub metadata: Json,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stop_sequences: Option<&'call Json>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub system: Option<&'call Json>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub temperature: Option<&'call Json>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub thinking: Option<&'call Json>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_choice: Option<&'call Json>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub top_k: Option<&'call Json>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub top_p: Option<&'call Json>,
    // the caller's own extras, forwarded by the executor turn only
    #[serde(flatten)]
    pub kwargs: &'call IndexMap<String, Json>,
}

// The public messages entry and the proxy router, as the loop reaches them.
#[async_trait]
pub trait AdvisorSubCalls: Send + Sync {
    // _resolve_advisor_router: the router serves this model directly or through a pattern
    fn serves(&self, model: &str) -> bool;

    // _call_messages_handler for the executor turn
    async fn executor(&self, call: AdvisorSubCall<'_>) -> Result<Json, MessagesExecuteError>;

    // advisor_router.aanthropic_messages: no tools, no caller extras, the router's own credentials
    async fn routed(&self, call: AdvisorSubCall<'_>) -> Result<Json, MessagesExecuteError>;

    // _call_messages_handler for the advisor model, with the tool's own credentials
    async fn direct(&self, call: AdvisorSubCall<'_>) -> Result<Json, MessagesExecuteError>;
}

pub fn install<T>(slot: &Mutex<Option<T>>, value: T) {
    if let Ok(mut guard) = slot.lock() {
        *guard = Some(value);
    }
}

#[must_use]
pub fn wired_port<T>(slot: &Mutex<Option<Weak<T>>>) -> Option<Arc<T>>
where
    T: ?Sized,
{
    let guard = slot.lock().ok()?;
    let weak = guard.as_ref()?;
    let upgraded = weak.upgrade();
    drop(guard);
    upgraded
}

#[must_use]
pub const fn status_class(status: Option<u16>) -> &'static str {
    match status {
        Some(401_u16) => "authentication_error",
        Some(403_u16) => "permission_error",
        Some(429_u16) => "rate_limit_error",
        Some(code) if code < 500_u16 => "invalid_request_error",
        Some(_) | None => "internal_server_error",
    }
}
