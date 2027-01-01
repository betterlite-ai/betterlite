pub mod error;
mod tests;

use std::sync::Arc;

use betterlite_context::agentic_callback::AgenticCallback;
use betterlite_context::agentic_loop_plan::JsonMap;
use betterlite_core::api::chat_agentic_loop::{ChatContinuation, ChatLoopCall, ChatLoopResult};
use betterlite_core::api::provider_chat_hooks::ProviderChatCall;
use betterlite_core::api::provider_chat_hooks::openai::run_openai_chat_hooks;
use betterlite_core::message_utilities::small_helpers::should_run_mock_completion;
use betterlite_models::decisions::Json;
use betterlite_models::params::classification::RESERVED_PARAMETER_NAMES;
use betterlite_openai::chat::deployment::Provider as Adapter;
use serde::Deserialize;

use self::error::ProviderStepError;

// the LiteLLM params of the attempt's kwargs that decide whether and with what the provider runs
#[derive(Deserialize)]
struct AttemptParams {
    mock_response: Option<Json>,
    mock_tool_calls: Option<Json>,
    mock_timeout: Option<Json>,
    additional_drop_params: Option<Vec<String>>,
}

// only OpenAIChatCompletion.acompletion runs provider hooks here, since no gateway provider reaches BaseLLMHTTPHandler.async_completion yet
pub async fn run_provider_hooks<Continuation>(
    chat: &ChatLoopCall<'_>,
    provider: &Adapter,
    callbacks: &[Arc<dyn AgenticCallback>],
    continuation: &Continuation,
) -> Result<Option<ChatLoopResult>, ProviderStepError>
where
    Continuation: ChatContinuation + ?Sized,
{
    match provider {
        Adapter::OpenAi { .. } => {}
        Adapter::Unsupported { .. } => return Ok(None),
    }
    let attempt: AttemptParams = serde_json::from_str(&serde_json::to_string(chat.kwargs)?)?;
    let Some((params, kwargs)) = provider_inputs(chat, attempt) else {
        return Ok(None);
    };
    let provider_call = ChatLoopCall {
        optional_params: &params,
        kwargs: &kwargs,
        ..*chat
    };
    let hooked = ProviderChatCall {
        chat: &provider_call,
        callbacks,
    };
    Ok(run_openai_chat_hooks(&hooked, continuation).await?)
}

// the provider's optional_params and litellm_params, or None for a mock, which completion answers before any provider runs
fn provider_inputs(chat: &ChatLoopCall<'_>, attempt: AttemptParams) -> Option<(JsonMap, JsonMap)> {
    let [response, tool_calls, timeout] = [
        attempt.mock_response,
        attempt.mock_tool_calls,
        attempt.mock_timeout,
    ]
    .map(|value| value.unwrap_or(Json::Null));
    if should_run_mock_completion(&response, &tool_calls, &timeout) {
        return None;
    }
    let dropped = attempt.additional_drop_params.unwrap_or_default();
    // get_optional_params hands the provider no LiteLLM param and nothing additional_drop_params names
    let params: JsonMap = chat
        .optional_params
        .iter()
        .filter(|&(name, _)| {
            !RESERVED_PARAMETER_NAMES.contains(&name.as_str()) && !dropped.contains(name)
        })
        .map(|(name, value)| (name.clone(), value.clone()))
        .collect();
    // litellm_params never repeat a provider param, so a hook's copy of them cannot send one back
    let kwargs: JsonMap = chat
        .kwargs
        .iter()
        .filter(|&(name, _)| !params.contains_key(name))
        .map(|(name, value)| (name.clone(), value.clone()))
        .collect();
    Some((params, kwargs))
}
