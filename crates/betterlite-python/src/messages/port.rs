use async_trait::async_trait;
use betterlite_core::api::messages_native_call::error::NativeMessagesFailure;
use betterlite_core::api::messages_native_call::seams::{NativeMessagesCall, NativeMessagesPort};
use betterlite_core::api::messages_native_execute::entry::MessagesEntryResult;
use betterlite_provider::api::messages_native_prepare::anthropic_send::failure::MessagesFailure;
use betterlite_provider::api::messages_native_prepare::anthropic_send::live_target::LiveAnthropicTarget;

use super::session::MessagesCore;

// The provider half of anthropic_messages_handler: the Anthropic host sends, reading the key and base per call.
#[async_trait]
impl NativeMessagesPort<()> for MessagesCore {
    #[cfg_attr(test, mutants::skip)]
    async fn execute(
        &self,
        call: NativeMessagesCall<()>,
    ) -> Result<MessagesEntryResult, NativeMessagesFailure> {
        let target = LiveAnthropicTarget {
            secrets: &self.secrets,
            use_bearer_for_custom_base: self.use_bearer_for_custom_base,
        };
        let answer = self.host.send_to(call, &target).await;
        answer.map_err(MessagesFailure::into_native)
    }
}
