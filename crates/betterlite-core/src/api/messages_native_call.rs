pub mod error;
pub mod metadata;
mod params;
mod prepare;
pub mod records;
pub mod seams;
mod selection;
mod service;
mod tests;

use records::{MessagesNativeCallInput, MessagesNativeCallResult};
use seams::{MessagesNativeCallSeams, NativeMessagesPort};

use self::error::MessagesNativeCallError;

// ProviderConfigManager.get_provider_anthropic_messages_config behind the provider arms
pub trait MessagesConfigSelector<C> {
    fn select(&self, provider: &str, model: &str) -> Option<C>;
}

// anthropic_messages_handler with its composition seams already resolved
pub struct AnthropicMessagesHandler<'handler, Selector: ?Sized> {
    seams: &'handler MessagesNativeCallSeams<'handler, Selector>,
}

impl<'handler, Selector: ?Sized> AnthropicMessagesHandler<'handler, Selector> {
    #[must_use]
    pub const fn new(seams: &'handler MessagesNativeCallSeams<'handler, Selector>) -> Self {
        Self { seams }
    }

    pub async fn anthropic_messages<C, Port>(
        &self,
        input: &MessagesNativeCallInput,
        port: &Port,
    ) -> Result<MessagesNativeCallResult, MessagesNativeCallError>
    where
        C: Send,
        Selector: MessagesConfigSelector<C> + Sync,
        Port: NativeMessagesPort<C>,
    {
        service::dispatch(input, self.seams, port).await
    }
}
