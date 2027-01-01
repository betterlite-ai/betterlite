pub(super) mod attempt;
pub mod error;
mod tests;

use std::borrow::Cow;
use std::sync::Arc;

use async_trait::async_trait;
use betterlite_context::agentic_callback::AgenticCallback;
use betterlite_context::agentic_loop_plan::{FollowupMessage, JsonMap, get_text};
use betterlite_core::api::chat_agentic_loop::{ChatContinuation, ChatLoopCall, ChatLoopResult};
use betterlite_core::api::provider_chat_hooks::ProviderChatCall;
use betterlite_core::api::provider_chat_hooks::openai::run_openai_chat_hooks;
use betterlite_models::controls::call_params::{
    DropParams, RequestCall, TrustedCall, call_params, normalize_drop_params,
};
use betterlite_models::headers::affinity::SessionMetadata;
use betterlite_sdk::call_wrapper::error::CallError;
use serde_json::value::to_raw_value;

use self::attempt::ProviderAttempt;
use self::error::ProviderStepError;
use super::sdk_hooks::chat::GatewayContinuation;

const STARTUP_INDEX: &str = "_betterlite_startup_index";

// main.py supplies only these request fields to get_litellm_params. In particular the main loop owns its counters.
const PROVIDER_FIELDS: &str = "api_key force_timeout logger_fn verbose api_base litellm_call_id \
    metadata model_info proxy_server_request preset_cache_key no-log cost_per_second \
    input_cost_per_second input_cost_per_token output_cost_per_second output_cost_per_token \
    cooldown_time text_completion azure_ad_token_provider user_continue_message base_model \
    litellm_trace_id litellm_session_id hf_model_name litellm_metadata \
    disable_add_transform_inline_image_block prompt_id prompt_variables ssl_verify \
    merge_reasoning_content_in_choices use_litellm_proxy api_version azure_ad_token \
    tenant_id client_id client_secret azure_username azure_password azure_scope max_retries \
    timeout litellm_request_debug tpm rpm use_xai_oauth gigachat_scope gigachat_auth_url \
    gigachat_access_token aws_region_name aws_access_key_id aws_secret_access_key \
    aws_session_token aws_session_name aws_profile_name aws_role_name aws_web_identity_token \
    aws_sts_endpoint aws_external_id aws_session_tags aws_bedrock_runtime_endpoint \
    aws_bedrock_project_id provider_affinity_header";

pub(super) async fn run_provider_hooks<Continuation>(
    chat: &ChatLoopCall<'_>,
    attempt: &ProviderAttempt,
    callbacks: &[Arc<dyn AgenticCallback>],
    continuation: &Continuation,
) -> Result<Option<ChatLoopResult>, ProviderStepError>
where
    Continuation: ChatContinuation + ?Sized,
{
    // A mock completion bypasses the provider and therefore has no prepared request.
    let Some(params) = attempt.take_params()? else {
        return Ok(None);
    };
    let kwargs = provider_kwargs(chat.kwargs)?;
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

fn provider_kwargs(request: &JsonMap) -> serde_json::Result<JsonMap> {
    let mut kwargs: JsonMap = PROVIDER_FIELDS
        .split_whitespace()
        .filter_map(|name| {
            request
                .get(name)
                .map(|value| (name.to_owned(), value.clone()))
        })
        .collect();
    kwargs.insert("acompletion".to_owned(), to_raw_value(&true)?);
    kwargs.insert("custom_llm_provider".to_owned(), to_raw_value("openai")?);
    if let Some(id) = request.get("id") {
        kwargs.insert("completion_call_id".to_owned(), id.clone());
    }
    if let Some(raw) = request.get("drop_params") {
        let drop_params: Option<DropParams> = serde_json::from_str(raw.get())?;
        let normalized = normalize_drop_params(drop_params.as_ref());
        kwargs.insert("drop_params".to_owned(), to_raw_value(&normalized)?);
    }
    // Both original metadata buckets affect retries even when only one supplies session IDs.
    let metadata = resolve_session(&mut kwargs)?;
    let routed = [metadata.metadata, metadata.litellm_metadata]
        .iter()
        .flatten()
        .any(|bucket| bucket.other.contains_key("model_group"));
    if routed {
        kwargs.insert("max_retries".to_owned(), to_raw_value(&0_u32)?);
    } else if let Some(retries) = request
        .get("num_retries")
        .filter(|value| value.get() != "null")
    {
        kwargs.insert("max_retries".to_owned(), retries.clone());
    }
    Ok(kwargs)
}

fn resolve_session(kwargs: &mut JsonMap) -> serde_json::Result<RequestCall> {
    let bucket = |name: &str| {
        let Some(raw) = kwargs.get(name) else {
            return Ok(None);
        };
        serde_json::from_str(raw.get())
    };
    let request = RequestCall {
        session_id: None,
        litellm_session_id: get_text(kwargs, "litellm_session_id"),
        litellm_trace_id: get_text(kwargs, "litellm_trace_id"),
        metadata: bucket("metadata")?,
        litellm_metadata: bucket("litellm_metadata")?,
    };
    // Forward the original JSON for the chosen metadata bucket so custom fields survive ID resolution.
    let resolved = call_params(&TrustedCall::default(), &request);
    if request
        .metadata
        .as_ref()
        .is_none_or(SessionMetadata::is_empty)
        && request
            .litellm_metadata
            .as_ref()
            .is_some_and(|bucket| !bucket.is_empty())
        && let Some(raw) = kwargs.get("litellm_metadata")
    {
        kwargs.insert("metadata".to_owned(), raw.clone());
    }
    for (name, value) in [
        ("litellm_session_id", resolved.litellm_session_id),
        ("litellm_trace_id", resolved.litellm_trace_id),
    ] {
        if let Some(id) = value {
            kwargs.insert(name.to_owned(), to_raw_value(&id)?);
        }
    }
    Ok(request)
}

pub(super) struct ProviderFollowup<'call> {
    pub(super) gateway: &'call GatewayContinuation,
    pub(super) request: &'call JsonMap,
}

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
        let gateway = self.gateway;
        // The router's TLS selection stays local to the continuation, outside callback kwargs.
        let mut forwarded = Cow::Borrowed(kwargs);
        if let Some(index) = self.request.get(STARTUP_INDEX) {
            forwarded
                .to_mut()
                .insert(STARTUP_INDEX.to_owned(), index.clone());
        }
        if gateway
            .deployment
            .drop_policy
            .additional_drop_params
            .is_empty()
        {
            return gateway.complete(model, messages, params, &forwarded).await;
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
        followup.complete(model, messages, params, &forwarded).await
    }
}
