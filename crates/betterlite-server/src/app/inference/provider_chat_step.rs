pub mod error;
mod tests;

use std::sync::Arc;

use async_trait::async_trait;
use betterlite_context::agentic_callback::AgenticCallback;
use betterlite_context::agentic_loop_plan::{FollowupMessage, JsonMap};
use betterlite_context::owned_parameter_names::{INTERNAL_KWARG_PREFIX, owned_names};
use betterlite_core::api::chat_agentic_loop::{ChatContinuation, ChatLoopCall, ChatLoopResult};
use betterlite_core::api::provider_chat_hooks::ProviderChatCall;
use betterlite_core::api::provider_chat_hooks::openai::run_openai_chat_hooks;
use betterlite_core::api::responses_parameters::nested::apply_nested_drop_params;
use betterlite_core::message_utilities::small_helpers::should_run_mock_completion;
use betterlite_models::decisions::Json;
use betterlite_models::params::classification::RESERVED_PARAMETER_NAMES;
use betterlite_openai::chat::deployment::Provider as Adapter;
use betterlite_sdk::call_wrapper::error::CallError;
use serde::Deserialize;

use self::error::ProviderStepError;
use super::sdk_hooks::chat::GatewayContinuation;

const REQUEST_ONLY: &[&str] = &[
    "model",
    "messages",
    "stream",
    "additional_drop_params",
    "allowed_openai_params",
];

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
    let [response, tool_calls, timeout] = [
        attempt.mock_response,
        attempt.mock_tool_calls,
        attempt.mock_timeout,
    ]
    .map(|value| value.unwrap_or(Json::Null));
    if should_run_mock_completion(&response, &tool_calls, &timeout) {
        return Ok(None);
    }
    let drops = attempt
        .additional_drop_params
        .as_deref()
        .unwrap_or_default();
    let (params, kwargs) = provider_inputs(chat.optional_params, chat.kwargs, drops)?;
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

fn provider_inputs(
    optional_params: &JsonMap,
    request: &JsonMap,
    drops: &[String],
) -> Result<(JsonMap, JsonMap), ProviderStepError> {
    // The search authorizer looks for the caller in the hook kwargs, including metadata.
    let owned = owned_names();
    let mut params: JsonMap = optional_params
        .iter()
        .filter(|&(name, _)| {
            !RESERVED_PARAMETER_NAMES.contains(&name.as_str())
                && !name.starts_with(INTERNAL_KWARG_PREFIX)
                && !owned.contains(name)
                && name != "litellm_params"
        })
        .map(|(name, value)| (name.clone(), value.clone()))
        .collect();
    // Split before dropping fields. The mapping controls belong to this call, even if a hook rebuilds the tools.
    let kwargs = request
        .iter()
        .filter(|&(name, _)| !REQUEST_ONLY.contains(&name.as_str()) && !params.contains_key(name))
        .map(|(name, value)| (name.clone(), value.clone()))
        .collect();
    params.retain(|name, _| !drops.contains(name));
    if drops.iter().any(|path| path.contains(['.', '['])) {
        let plain = serde_json::from_str(&serde_json::to_string(&params)?)?;
        let kept = apply_nested_drop_params(plain, drops)?;
        params = serde_json::from_str(&serde_json::to_string(&kept)?)?;
    }
    Ok((params, kwargs))
}

pub(super) struct ProviderFollowup<'call>(pub(super) &'call GatewayContinuation);

#[async_trait]
impl ChatContinuation for ProviderFollowup<'_> {
    type Error = CallError;

    async fn complete(
        &self,
        model: &str,
        messages: &[FollowupMessage],
        params: &JsonMap,
        kwargs: &JsonMap,
    ) -> Result<ChatLoopResult, CallError> {
        let gateway = self.0;
        if gateway
            .deployment
            .drop_policy
            .additional_drop_params
            .is_empty()
        {
            return gateway.complete(model, messages, params, kwargs).await;
        }
        // A provider rerun calls acompletion directly. The transport must not fall back to the router's drop list.
        let mut deployment = gateway.deployment.clone();
        deployment.drop_policy.additional_drop_params.clear();
        let followup = GatewayContinuation {
            deployment,
            target: gateway.target.clone(),
            hooks: gateway.hooks.clone(),
            logging: gateway.logging.clone(),
            clock: gateway.clock.clone(),
        };
        followup.complete(model, messages, params, kwargs).await
    }
}
