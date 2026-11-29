use betterlite_models::decisions::Json;
use betterlite_models::identity::provider_id::ProviderId;
use indexmap::IndexMap;

use crate::api::messages_reasoning_route::seams::{BridgePolicy, BridgeRequest};
use crate::responses_bridge::ModelInfoError;

use super::records::{
    CACHE_CONTROL_TTL_KEY, CallSettings, MESSAGES_ENDPOINT, SUPPORTED_ENDPOINTS_KEY,
};

const OPENAI: &str = "openai";
const RESPONSES_MODE: &str = "responses";

// providers.json registers these slugs, but litellm.types.utils.LlmProviders does not, and the source asks that set
#[rustfmt::skip]
const REGISTRY_ONLY_PROVIDERS: [ProviderId; 8] = [
    ProviderId::Abliteration, ProviderId::Aihubmix, ProviderId::Crusoe, ProviderId::Empiriolabs,
    ProviderId::Gmi, ProviderId::Llamagate, ProviderId::Sarvam, ProviderId::Veniceai,
];

// custom_llm_provider in [provider.value for provider in LlmProviders]
#[must_use]
pub(super) fn is_known_provider(provider: &str) -> bool {
    match provider.parse::<ProviderId>() {
        Ok(id) => !REGISTRY_ONLY_PROVIDERS.contains(&id),
        Err(_unparsed) => false,
    }
}

// _deployment_passes_through_anthropic_messages: a dict with "/v1/messages" among its supported endpoints
#[must_use]
pub(super) fn deployment_passes_through(model_info: Option<&Json>) -> bool {
    let Some(Json::Object(fields)) = model_info else {
        return false;
    };
    match fields.get(SUPPORTED_ENDPOINTS_KEY) {
        Some(Json::List(endpoints)) => endpoints
            .iter()
            .any(|endpoint| matches!(endpoint, Json::Text(text) if text == MESSAGES_ENDPOINT)),
        _ => false,
    }
}

// _deployment_supports_cache_control_ttl: a dict whose cache_control_ttl is the literal true
#[must_use]
pub(super) fn supports_cache_control_ttl(model_info: Option<&Json>) -> bool {
    matches!(
        model_info,
        Some(Json::Object(fields))
            if matches!(fields.get(CACHE_CONTROL_TTL_KEY), Some(Json::Bool(true)))
    )
}

// _bridges_to_responses_api: model_info.get("mode") answers "responses", with a missing mode never matching
fn bridges_to_responses_api(
    model: &str,
    provider: &str,
    bridge: &(dyn BridgePolicy + Send + Sync),
) -> Result<bool, ModelInfoError> {
    let effort = IndexMap::new();
    let outcome = bridge.bridge(&BridgeRequest {
        model,
        custom_llm_provider: provider,
        web_search_options: None,
        tools: None,
        reasoning_effort: &effort,
        api_base: None,
    })?;
    Ok(outcome.mode.as_deref() == Some(RESPONSES_MODE))
}

// _responses_mode_is_lost_by_prefix_strip: the requested id bridges while the stripped id no longer does
fn responses_mode_is_lost_by_prefix_strip(
    requested_model: &str,
    resolved_model: &str,
    provider: &str,
    bridge: &(dyn BridgePolicy + Send + Sync),
) -> Result<bool, ModelInfoError> {
    if requested_model == resolved_model {
        return Ok(false);
    }
    Ok(bridges_to_responses_api(requested_model, provider, bridge)?
        && !bridges_to_responses_api(resolved_model, provider, bridge)?)
}

// _should_route_to_responses_api: the setting opts out, openai always bridges, and an unset id never does
pub(super) fn should_route_to_responses_api(
    settings: &CallSettings,
    provider: Option<&str>,
    requested_model: Option<&str>,
    resolved_model: Option<&str>,
    bridge: &(dyn BridgePolicy + Send + Sync),
) -> Result<bool, ModelInfoError> {
    if settings.use_chat_completions_url_for_anthropic_messages {
        return Ok(false);
    }
    if provider == Some(OPENAI) {
        return Ok(true);
    }
    let (Some(provider), Some(requested), Some(resolved)) =
        (provider, requested_model, resolved_model)
    else {
        return Ok(false);
    };
    responses_mode_is_lost_by_prefix_strip(requested, resolved, provider, bridge)
}
