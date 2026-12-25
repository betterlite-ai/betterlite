use betterlite_context::agentic_loop_plan::{AgenticLoopPlan, AgenticLoopRequestPatch};

use crate::api::chat_agentic_loop::error::ChatCallError;
use crate::api::chat_agentic_loop::followup::projection::{
    KwargsProjection, filtered_kwargs, projected_kwargs,
};
use crate::api::chat_agentic_loop::followup::{followup_model, merged_params};
use crate::api::chat_agentic_loop::settings::AgenticSettings;
use crate::api::chat_agentic_loop::{
    CUSTOM_LLM_PROVIDER_KEY, ChatContinuation, ChatLoopCall, ChatLoopResult,
};

mod tests;

// BaseLLMHTTPHandler filters only the request kwargs with these, and the patch's kwargs pass as the hook gave them
const DROPPED_PREFIXES: [&str; 2] = ["_websearch_interception", "_compression_interception"];

const INTERNAL_PARAMS: [&str; 7] = [
    "_websearch_interception",
    "acompletion",
    "litellm_logging_obj",
    CUSTOM_LLM_PROVIDER_KEY,
    "model_alias_map",
    "stream_response",
    "custom_prompt_dict",
];

pub(crate) struct PlanFollowup<'call, Continuation: ?Sized> {
    pub plan: &'call AgenticLoopPlan,
    pub chat: &'call ChatLoopCall<'call>,
    pub settings: &'call AgenticSettings,
    pub fingerprint: &'call str,
    pub continuation: &'call Continuation,
}

// unlike B8294's executor this one keeps tool_choice and runs no post hook, cleanup hook, metadata merge or fake stream
pub(crate) async fn execute_plan<Continuation>(
    followup: &PlanFollowup<'_, Continuation>,
) -> Result<ChatLoopResult, ChatCallError<Continuation::Error>>
where
    Continuation: ChatContinuation + ?Sized,
{
    let empty = AgenticLoopRequestPatch::default();
    let patch = followup.plan.request_patch.as_ref().unwrap_or(&empty);
    let Some(messages) = patch.messages.as_deref() else {
        return Err(ChatCallError::MissingMessages);
    };
    let chat = followup.chat;
    let model = followup_model(patch, chat.model, chat.custom_llm_provider);
    let params = merged_params(chat.optional_params, patch)?;
    let request_kwargs = filtered_kwargs(chat.kwargs, &DROPPED_PREFIXES, &INTERNAL_PARAMS);
    let kwargs = projected_kwargs::<Continuation::Error>(&KwargsProjection {
        request_kwargs: &request_kwargs,
        patch_kwargs: &patch.kwargs,
        params: &params,
        settings: followup.settings,
        fingerprint: followup.fingerprint,
    })?;
    followup
        .continuation
        .complete(&model, messages, &params, &kwargs)
        .await
        .map_err(ChatCallError::Completion)
}
