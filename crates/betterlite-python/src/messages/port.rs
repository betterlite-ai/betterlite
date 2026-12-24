use async_trait::async_trait;
use betterlite_core::api::messages_native_call::error::NativeMessagesFailure;
use betterlite_core::api::messages_native_call::seams::{NativeMessagesCall, NativeMessagesPort};
use betterlite_core::api::messages_native_execute::entry::MessagesEntryResult;
use betterlite_provider::api::messages_native_prepare::anthropic_send::failure::MessagesFailure;
use betterlite_provider::api::messages_native_prepare::anthropic_send::send::AnthropicTarget;

use super::session::MessagesCore;

// The provider half of anthropic_messages_handler: B10247's Anthropic host sends for this session over the settings it built.
#[async_trait]
impl NativeMessagesPort<()> for MessagesCore {
    #[cfg_attr(test, mutants::skip)]
    async fn execute(
        &self,
        call: NativeMessagesCall<()>,
    ) -> Result<MessagesEntryResult, NativeMessagesFailure> {
        let target = AnthropicTarget {
            settings: &self.settings,
        };
        let answer = self.host.send_to(call, &target, None).await;
        answer.map_err(MessagesFailure::into_native)
    }
}
