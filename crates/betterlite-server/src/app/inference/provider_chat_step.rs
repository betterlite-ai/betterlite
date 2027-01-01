mod tests;

use std::sync::Arc;

use betterlite_context::agentic_callback::AgenticCallback;
use betterlite_core::api::chat_agentic_loop::{ChatContinuation, ChatLoopCall, ChatLoopResult};
use betterlite_core::api::provider_chat_hooks::ProviderChatCall;
use betterlite_core::api::provider_chat_hooks::error::ProviderHookError;
use betterlite_core::api::provider_chat_hooks::openai::run_openai_chat_hooks;
use betterlite_openai::chat::deployment::Provider as Adapter;

// only OpenAIChatCompletion.acompletion runs provider hooks here, since no gateway provider reaches BaseLLMHTTPHandler.async_completion yet
pub(crate) async fn provider_chat_step<Continuation>(
    chat: &ChatLoopCall<'_>,
    provider: &Adapter,
    callbacks: &[Arc<dyn AgenticCallback>],
    continuation: &Continuation,
) -> Result<Option<ChatLoopResult>, ProviderHookError>
where
    Continuation: ChatContinuation + ?Sized,
{
    match provider {
        Adapter::OpenAi { .. } => {
            run_openai_chat_hooks(&ProviderChatCall { chat, callbacks }, continuation).await
        }
        Adapter::Unsupported { .. } => Ok(None),
    }
}
