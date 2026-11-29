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
use self::prepare::prepare;
use self::service::{bridge_result, execute_native, native_target, short_circuit};

// ProviderConfigManager.get_provider_anthropic_messages_config behind the provider arms
pub trait MessagesConfigSelector<C> {
    fn select(&self, provider: &str, model: &str) -> Option<C>;
}

// anthropic_messages_handler with its composition seams already resolved
pub struct AnthropicMessagesHandler<'handler, Selector: ?Sized> {
    pub seams: &'handler MessagesNativeCallSeams<'handler, Selector>,
}

impl<'handler, Selector: ?Sized> AnthropicMessagesHandler<'handler, Selector> {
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
        let prepared = prepare(input, self.seams.provider, self.seams.cache)?;
        if let Some(result) = short_circuit(&prepared, self.seams.mcp)? {
            return Ok(result);
        }
        if let Some(target) = native_target(&prepared, self.seams.selector) {
            return execute_native(&prepared, target, self.seams.catalogs, port).await;
        }
        bridge_result(&prepared, self.seams.bridge)
    }
}
