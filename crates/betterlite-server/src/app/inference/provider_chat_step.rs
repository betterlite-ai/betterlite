pub mod error;
mod tests;

use std::sync::Arc;

use async_trait::async_trait;
use betterlite_context::agentic_callback::AgenticCallback;
use betterlite_context::agentic_loop_plan::{FollowupMessage, JsonMap};
use betterlite_context::non_default_params::Params;
use betterlite_context::non_default_params::pre_process::{
    PreProcessOptions, PreProcessRequest, pre_process_non_default_params,
};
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
use serde_json::value::to_raw_value;

use self::error::ProviderStepError;
use super::sdk_hooks::chat::GatewayContinuation;

const REQUEST_ONLY: &[&str] = &[
    "model",
    "messages",
    "stream",
    "additional_drop_params",
    "allowed_openai_params",
    "default_headers",
    "_skip_mcp_handler",
    "_skip_responses_api_bridge",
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
    // Keep caller metadata and router state out of the OpenAI extra_body.
    let owned = owned_names();
    let is_kwarg = |name: &str| {
        RESERVED_PARAMETER_NAMES.contains(&name)
            || name.starts_with(INTERNAL_KWARG_PREFIX)
            || matches!(name, "_betterlite_startup_index" | "litellm_params")
            || owned.iter().any(|key| key == name)
    };
    let fields = optional_params
        .iter()
        .filter(|&(name, _)| !REQUEST_ONLY.contains(&name.as_str()) && !is_kwarg(name))
        .map(|(name, value)| Ok((name.clone(), serde_json::from_str(value.get())?)))
        .collect::<Result<Params, serde_json::Error>>()?;
    // A null or dropped request field must not overwrite the merged parameters on rerun.
    let kwargs = request
        .iter()
        .filter(|&(name, _)| !REQUEST_ONLY.contains(&name.as_str()) && is_kwarg(name))
        .map(|(name, value)| (name.clone(), value.clone()))
        .collect();
    Ok((openai_params(&fields, drops)?, kwargs))
}

fn openai_params(fields: &Params, drops: &[String]) -> Result<JsonMap, ProviderStepError> {
    let inputs = PreProcessRequest {
        passed_params: &Params::new(),
        special_params: fields,
        custom_llm_provider: "openai",
        additional_drop_params: drops,
        provider_config: None,
    };
    let options = PreProcessOptions {
        remove_sensitive_keys: false,
        add_provider_specific_params: true,
    };
    let merged = pre_process_non_default_params(&inputs, options)?;
    let kept = apply_nested_drop_params(merged, drops)?;
    let params = kept
        .into_iter()
        .map(|(name, value)| Ok((name, to_raw_value(&value)?)))
        .collect::<Result<JsonMap, serde_json::Error>>()?;
    Ok(params)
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
