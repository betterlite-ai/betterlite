use std::sync::atomic::Ordering;

use betterlite_config::sections::fallback_plans as plans_section;
use betterlite_config::sections::fallback_plans::chains::FallbackChainEntry;
use betterlite_config::sections::routing_timeouts as timeouts_section;
use betterlite_models::decisions::Json;
use betterlite_sdk::router_completion::RouterSettings;

use crate::state::ServerState;

#[must_use]
pub(super) fn router_settings(state: &ServerState) -> RouterSettings {
    let plans = &state.config.sections.fallback_plans;
    RouterSettings {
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
        default_litellm_params: timeouts_section::default_litellm_params(
            &state.config,
            &state.shared.environment,
        ),
        fallbacks: chains_json(&plans.fallbacks),
        context_window_fallbacks: chains_json(&plans.context_window_fallbacks),
        content_policy_fallbacks: chains_json(&plans.content_policy_fallbacks),
        expose_router_debug_in_errors: plans_section::expose_router_debug_in_errors(
            &state.config,
            &state.shared.environment,
        ),
    }
}

#[must_use]
pub(super) fn chains_json(entries: &[FallbackChainEntry]) -> Json {
    if entries.is_empty() {
        return Json::Null;
    }
    let Ok(text) = serde_json::to_string(entries) else {
        return Json::Null;
    };
    serde_json::from_str::<Json>(&text).unwrap_or(Json::Null)
}
