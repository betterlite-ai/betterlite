pub mod batch_calls;
pub mod batch_retrieve;
mod bridge;
pub mod call_types;
pub(crate) mod chains;
pub mod controls;
pub mod cooled;
pub mod deployments;
pub mod endpoints;
mod errors;
pub mod fallbacks;
pub mod messages_attempt;
pub mod messages_call;
pub mod messages_entry;
mod messages_stream;
pub mod pre_call;
pub mod providers;
pub mod refusal;
mod support;
mod tests;
mod timeouts;
use async_trait::async_trait;
use betterlite_core::api::messages_dispatch::records::MessagesDispatchInput;
use betterlite_core::api::messages_native_call::records::{
    MessagesForwardCall, MessagesNativeCallResult,
};
use betterlite_provider::api::messages_native_prepare::anthropic_send::failure::MessagesFailure;
use betterlite_redact::secret::Redactor;
use betterlite_sdk::router_generic::ports::{
    MessagesCallAnswer, MessagesLog, MessagesStreamSource,
};
use std::sync::Arc;

pub struct MessagesDispatchResult {
    pub result: MessagesNativeCallResult,
    pub source: Arc<dyn MessagesStreamSource>,
}

#[async_trait]
pub trait MessagesDispatcher: Send + Sync {
    fn bind_logging(
        &self,
        _log: MessagesLog,
    ) -> Result<Arc<dyn MessagesDispatcher>, MessagesFailure> {
        Err(MessagesFailure::plain(String::from(
            "the messages dispatcher does not support request logging",
        )))
    }

    async fn dispatch(
        &self,
        input: MessagesDispatchInput,
    ) -> Result<MessagesDispatchResult, MessagesFailure>;
    async fn chat(&self, call: MessagesForwardCall) -> Result<MessagesCallAnswer, MessagesFailure>;
    fn redactor(&self) -> &Redactor;
}
