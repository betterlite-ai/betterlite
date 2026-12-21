mod chains;
pub mod controls;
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
use betterlite_core::api::messages_native_call::records::MessagesNativeCallResult;
use betterlite_provider::api::messages_native_prepare::anthropic_send::failure::MessagesFailure;

// The messages handler and its failure redactor behind MessagesCall, implemented by server B8631 and Python B6022.
#[async_trait]
pub trait MessagesDispatcher: Send + Sync {
    async fn dispatch(
        &self,
        input: MessagesDispatchInput,
    ) -> Result<MessagesNativeCallResult, MessagesFailure>;
}
