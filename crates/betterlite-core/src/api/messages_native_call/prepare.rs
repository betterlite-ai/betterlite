use betterlite_anthropic::message_replay::provider_fields::strip_provider_specific_fields;
use betterlite_anthropic::message_replay::tool_ids::sanitize_tool_use_ids;
use betterlite_anthropic::message_replay::{BlockStrip, strip_blocks};
use betterlite_anthropic::web_replay::flatten_web_search_results;
use betterlite_models::decisions::Json;
use betterlite_models::resolution::ResolutionError;
use betterlite_prompts::arguments::json::Json as PromptJson;
use indexmap::IndexMap;
use secrecy::ExposeSecret;

use super::error::MessagesNativeCallError;
use super::metadata::{self, AnthropicMetadata};
use super::records::{
    IS_ASYNC_KEY, MessagesForwardCall, MessagesNativeCallInput, MessagesNativeRequest,
    PRESANITIZED_KEY, SKIP_MCP_KEY,
};
use crate::api::messages_native_execute::seams::{
    CacheControlHook, CacheControlOutcome, CacheControlRequest,
};
use crate::api::messages_native_transform::error::TransformError;
use crate::api::messages_reasoning_route::seams::{
    ProviderLookup, ProviderResolution, ResolvedTarget,
};

// The kwargs pops the handler makes before any branch runs. None of them is a provider parameter.
pub(super) struct CallerFlags {
    pub(super) is_async: bool,
    pub(super) skip_mcp: bool,
}

// The request after sanitizing, the cache hook, metadata validation and provider resolution
pub(super) struct Prepared<'input> {
    pub(super) input: &'input MessagesNativeCallInput,
    pub(super) messages: Vec<Json>,
    pub(super) system: Option<Json>,
    pub(super) metadata: Option<AnthropicMetadata>,
    pub(super) max_tokens: i64,
    pub(super) stream: bool,
    pub(super) kwargs: IndexMap<String, Json>,
    pub(super) flags: CallerFlags,
    pub(super) resolved: ResolvedTarget,
}

pub(super) fn prepare<'input>(
    input: &'input MessagesNativeCallInput,
    provider: &(dyn ProviderResolution + Send + Sync),
    cache: &(dyn CacheControlHook + Send + Sync),
) -> Result<Prepared<'input>, MessagesNativeCallError> {
    let request = &input.request;
    let mut kwargs = input.forwarded.clone();
    // The async wrapper's marker is popped first, before the cache hook sees the kwargs
    let presanitized = matches!(
        kwargs.shift_remove(PRESANITIZED_KEY),
        Some(Json::Bool(true))
    ) || request.presanitized;
    let messages = if presanitized {
        request.messages.clone()
    } else {
        sanitize_messages(&request.messages)?
    };
    let CacheControlOutcome {
        messages: injected_messages,
        system,
    } = cache.maybe_inject_cache_control(CacheControlRequest {
        messages: &messages,
        system: request.system.as_ref(),
        kwargs: &mut kwargs,
        model: &request.model,
        custom_llm_provider: request.custom_llm_provider.as_deref(),
        tools: request.tools.as_deref(),
        api_base: request.api_base.as_deref(),
    })?;
    let metadata = metadata::validate(request.metadata.as_ref())?;
    let flags = caller_flags(&mut kwargs);
    Ok(Prepared {
        input,
        messages: injected_messages,
        system,
        metadata,
        max_tokens: request
            .max_tokens
            .unwrap_or(input.settings.default_max_tokens),
        stream: request.stream,
        kwargs,
        flags,
        resolved: resolve_provider(request, provider)?,
    })
}

// Both internal flags are popped after the cache hook, and only a literal true turns one on
fn caller_flags(kwargs: &mut IndexMap<String, Json>) -> CallerFlags {
    CallerFlags {
        is_async: matches!(kwargs.shift_remove(IS_ASYNC_KEY), Some(Json::Bool(true))),
        skip_mcp: matches!(kwargs.shift_remove(SKIP_MCP_KEY), Some(Json::Bool(true))),
    }
}

// B571, then B572, then the web-search flattening the sync entry point did not get from its caller
fn sanitize_messages(messages: &[Json]) -> Result<Vec<Json>, MessagesNativeCallError> {
    let encoded = serde_json::to_vec(messages).map_err(TransformError::from)?;
    let prompt_messages: Vec<PromptJson> =
        serde_json::from_slice(&encoded).map_err(TransformError::from)?;
    let stripped = strip_blocks(&prompt_messages, BlockStrip::EmptyContent);
    let with_ids = sanitize_tool_use_ids(&stripped);
    let reencoded = serde_json::to_vec(&with_ids).map_err(TransformError::from)?;
    let contract: Vec<Json> = serde_json::from_slice(&reencoded).map_err(TransformError::from)?;
    Ok(flatten_web_search_results(&contract))
}

// strip_provider_specific_fields_from_anthropic_messages: only the native call loses LiteLLM's own block keys
pub(super) fn strip_provider_fields(
    messages: &[Json],
) -> Result<Vec<Json>, MessagesNativeCallError> {
    let encoded = serde_json::to_vec(messages).map_err(TransformError::from)?;
    let prompt_messages: Vec<PromptJson> =
        serde_json::from_slice(&encoded).map_err(TransformError::from)?;
    let stripped = strip_provider_specific_fields(&prompt_messages);
    let reencoded = serde_json::to_vec(&stripped).map_err(TransformError::from)?;
    let contract: Vec<Json> = serde_json::from_slice(&reencoded).map_err(TransformError::from)?;
    Ok(contract)
}

// get_llm_provider(model, custom_llm_provider, api_base, api_key), whose answer is never None for a named model
fn resolve_provider(
    request: &MessagesNativeRequest,
    provider: &(dyn ProviderResolution + Send + Sync),
) -> Result<ResolvedTarget, MessagesNativeCallError> {
    let api_key = request.api_key.as_ref().map(ExposeSecret::expose_secret);
    provider
        .resolve(&ProviderLookup {
            model: Some(request.model.as_str()),
            custom_llm_provider: request.custom_llm_provider.as_deref(),
            api_base: request.api_base.as_deref(),
            api_key,
        })
        .ok_or_else(|| ResolutionError::MissingProvider {
            model: request.model.clone(),
        })
        .map_err(MessagesNativeCallError::from)
}

// The arguments a bridge or the MCP loop receives: the original model for a bridge, the resolved one for MCP
pub(super) fn forward_call(prepared: &Prepared<'_>, model: &str) -> MessagesForwardCall {
    let request = &prepared.input.request;
    MessagesForwardCall {
        model: model.to_owned(),
        max_tokens: prepared.max_tokens,
        messages: prepared.messages.clone(),
        metadata: prepared.metadata.clone(),
        stop_sequences: request.stop_sequences.clone(),
        stream: prepared.stream,
        system: prepared.system.clone(),
        temperature: request.temperature,
        thinking: request.thinking.clone(),
        tool_choice: request.tool_choice.clone(),
        tools: request.tools.clone(),
        top_k: request.top_k,
        top_p: request.top_p,
        api_key: request.api_key.clone(),
        api_base: request.api_base.clone(),
        client: request.client.clone(),
        custom_llm_provider: prepared.resolved.provider.clone(),
        is_async: prepared.flags.is_async,
        kwargs: prepared.kwargs.clone(),
    }
}
