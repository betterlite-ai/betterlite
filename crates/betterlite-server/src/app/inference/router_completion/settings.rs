use std::sync::atomic::Ordering;

use betterlite_config::sections::fallback_plans::chains::FallbackChainEntry;
use betterlite_models::decisions::Json;
use betterlite_sdk::router_completion::RouterSettings;

use super::RouterPortError;
use crate::state::ServerState;

pub(super) fn router_settings(state: &ServerState) -> Result<RouterSettings, RouterPortError> {
    let plans = &state.config.sections.fallback_plans;
    let timeouts = &state.config.sections.routing_timeouts;
    Ok(RouterSettings {
        cache_responses: state
            .shared
            .router
            .get()
            .is_some_and(|router| router.cache_responses.load(Ordering::SeqCst)),
        default_priority: state
            .config
            .sections
            .request_scheduler
            .default_priority
            .map(i64::from),
        default_litellm_params: timeouts.default_litellm_params.clone(),
        fallbacks: chains_json(&plans.fallbacks)?,
        context_window_fallbacks: chains_json(&plans.context_window_fallbacks)?,
        content_policy_fallbacks: chains_json(&plans.content_policy_fallbacks)?,
        expose_router_debug_in_errors: timeouts.expose_router_debug_in_errors,
    })
}

pub(super) fn chains_json(entries: &[FallbackChainEntry]) -> Result<Json, RouterPortError> {
    if entries.is_empty() {
        return Ok(Json::Null);
    }
    let serialized = serde_json::to_value(entries)
        .map_err(|source| RouterPortError::Chains(Box::new(source)))?;
    serde_json::from_value::<Json>(serialized)
        .map_err(|source| RouterPortError::Chains(Box::new(source)))
}
