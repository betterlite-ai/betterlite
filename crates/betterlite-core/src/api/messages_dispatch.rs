pub mod error;
pub mod project;
pub mod records;
mod tests;

use super::messages_native_call::AnthropicMessagesHandler;
use super::messages_native_call::MessagesConfigSelector;
use super::messages_native_call::records::MessagesNativeCallInput;
use super::messages_native_call::seams::{MessagesNativeCallSeams, NativeMessagesPort};

use self::error::MessagesDispatchError;
use self::project::{native_request, resolved_provider, route_context};
use self::records::{MessagesDispatchInput, MessagesDispatchResult};

// anthropic_messages_handler and anthropic_messages with the composition seams already resolved: the native-only host
pub struct MessagesPublicDispatch<'dispatch, Selector: ?Sized> {
    pub native: &'dispatch MessagesNativeCallSeams<'dispatch, Selector>,
}

impl<Selector: ?Sized> MessagesPublicDispatch<'_, Selector> {
    pub async fn dispatch<C, Port>(
        &self,
        input: &MessagesDispatchInput,
        port: &Port,
    ) -> Result<MessagesDispatchResult, MessagesDispatchError>
    where
        C: Send,
        Selector: MessagesConfigSelector<C> + Sync,
        Port: NativeMessagesPort<C>,
    {
        let request = native_request(input)?;
        let context = route_context(
            &request.model,
            resolved_provider(&request, self.native.provider),
        );
        // the executor runs the bound request the projection just accepted, with its settings and kwargs
        let Some(bound) = input.request.clone() else {
            return Err(MessagesDispatchError::NotProjected);
        };
        let call = MessagesNativeCallInput {
            request: bound,
            settings: input.settings,
            forwarded: input.forwarded.clone(),
        };
        let outcome = AnthropicMessagesHandler { seams: self.native }
            .anthropic_messages(&call, port)
            .await?;
        Ok(MessagesDispatchResult {
            request,
            context,
            outcome,
        })
    }
}
