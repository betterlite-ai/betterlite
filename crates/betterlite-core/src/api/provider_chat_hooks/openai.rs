use betterlite_context::agentic_callback::{AgenticCallback, AgenticLoopCall};
use betterlite_context::agentic_loop_plan::FollowupMessage;

use super::error::ProviderHookError;
use super::{ProviderChatCall, chat_gate, provider_kwargs, run_and_send};
use crate::api::chat_agentic_loop::entry::parse_tools;
use crate::api::chat_agentic_loop::error::ChatCallError;
use crate::api::chat_agentic_loop::{ChatContinuation, ChatLoopCall, ChatLoopResult};

mod tests;

enum OpenAiStep {
    Next,
    Done(Option<ChatLoopResult>),
}

// OpenAIChatCompletion's loop has no ceiling: it reads no settings, checks no safety and never builds a plan
pub async fn run_openai_chat_hooks<Continuation>(
    call: &ProviderChatCall<'_>,
    continuation: &Continuation,
) -> Result<Option<ChatLoopResult>, ProviderHookError>
where
    Continuation: ChatContinuation + ?Sized,
{
    let callbacks_count = call.callbacks.len();
    tracing::debug!("LiteLLM.AgenticHooks: callbacks_count={callbacks_count}");
    let tools = parse_tools(call.chat.optional_params)?;
    let tools_count = tools.len();
    tracing::debug!("LiteLLM.AgenticHooks: tools_count={tools_count}");
    for callback in call.callbacks {
        match openai_step(callback.as_ref(), call.chat, &tools, continuation).await {
            Ok(OpenAiStep::Done(result)) => return Ok(result),
            Ok(OpenAiStep::Next) => {}
            Err(error) => tracing::error!(
                "LiteLLM.AgenticHookError: Exception in agentic completion hooks for OpenAI: {error}"
            ),
        }
    }
    Ok(None)
}

// the whole step sits in LiteLLM's one guard, so a failed follow-up send moves on to the next callback too
async fn openai_step<Continuation>(
    callback: &dyn AgenticCallback,
    chat: &ChatLoopCall<'_>,
    tools: &[FollowupMessage],
    continuation: &Continuation,
) -> Result<OpenAiStep, ChatCallError<Continuation::Error>>
where
    Continuation: ChatContinuation + ?Sized,
{
    let gate = chat_gate(callback, chat, tools, false).await?;
    if !gate.run {
        return Ok(OpenAiStep::Next);
    }
    let hook_kwargs = provider_kwargs(chat)?;
    let loop_call = AgenticLoopCall {
        tools: &gate.tools,
        model: chat.model,
        messages: chat.messages,
        response: chat.response,
        optional_params: chat.optional_params,
        logging: chat.logging.agentic(),
        stream: false,
        kwargs: &hook_kwargs,
    };
    let answer = run_and_send(callback, &loop_call, continuation).await?;
    Ok(OpenAiStep::Done(answer))
}
