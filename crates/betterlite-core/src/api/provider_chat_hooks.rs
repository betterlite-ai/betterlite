pub mod error;
mod followup;
pub mod http_handler;
pub mod openai;

// shared fakes for the provider loops' module tests
pub(crate) mod tests;

use std::sync::Arc;

use betterlite_context::agentic_callback::error::AgenticHookError;
use betterlite_context::agentic_callback::{
    AgenticCall, AgenticCallback, AgenticGate, AgenticLoopCall,
};
use betterlite_context::agentic_loop_plan::{FollowupMessage, JsonMap};
use serde_json::value::to_raw_value;

use crate::api::chat_agentic_loop::error::ChatCallError;
use crate::api::chat_agentic_loop::followup::projection::filtered_kwargs;
use crate::api::chat_agentic_loop::{
    CUSTOM_LLM_PROVIDER_KEY, ChatContinuation, ChatLoopCall, ChatLoopResult,
};

// one provider loop run: B8294's call inputs and litellm.callbacks in registration order
pub struct ProviderChatCall<'call> {
    pub chat: &'call ChatLoopCall<'call>,
    pub callbacks: &'call [Arc<dyn AgenticCallback>],
}

// both provider loops ask the chat-only gate with the kwargs as the provider got them
async fn chat_gate(
    callback: &dyn AgenticCallback,
    chat: &ChatLoopCall<'_>,
    tools: &[FollowupMessage],
    stream: bool,
) -> Result<AgenticGate, AgenticHookError> {
    callback
        .should_run_chat_agentic_loop(&AgenticCall {
            response: chat.response,
            model: chat.model,
            messages: chat.messages,
            tools: Some(tools),
            stream,
            custom_llm_provider: chat.custom_llm_provider,
            kwargs: chat.kwargs,
        })
        .await
}

// run and plan get a copy with the provider set, and B4119's chat patch reads it to prefix the model
fn provider_kwargs(chat: &ChatLoopCall<'_>) -> Result<JsonMap, serde_json::Error> {
    let mut kwargs = chat.kwargs.clone();
    kwargs.insert(
        CUSTOM_LLM_PROVIDER_KEY.to_owned(),
        to_raw_value(chat.custom_llm_provider)?,
    );
    Ok(kwargs)
}

// LiteLLM's run hook sends the follow-up itself; here the hook gives the request and the loop sends it
async fn run_and_send<Continuation>(
    callback: &dyn AgenticCallback,
    loop_call: &AgenticLoopCall<'_>,
    continuation: &Continuation,
) -> Result<Option<ChatLoopResult>, ChatCallError<Continuation::Error>>
where
    Continuation: ChatContinuation + ?Sized,
{
    let Some(patch) = callback.run_chat_agentic_loop(loop_call).await? else {
        return Ok(None);
    };
    let Some(messages) = patch.messages.as_deref() else {
        return Err(ChatCallError::MissingMessages);
    };
    let model = patch.model.as_deref().unwrap_or(loop_call.model);
    // the gateway's kwargs are the whole request, while LiteLLM's litellm_params never repeat a request param
    let request_params: Vec<&str> = loop_call
        .optional_params
        .keys()
        .map(String::as_str)
        .collect();
    let kwargs = filtered_kwargs(&patch.kwargs, &[], &request_params);
    let answer = continuation
        .complete(model, messages, &patch.optional_params, &kwargs)
        .await
        .map_err(ChatCallError::Completion)?;
    Ok(Some(answer))
}
