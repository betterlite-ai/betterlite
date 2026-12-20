use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use betterlite_cache::backend::memory::local::LocalMemoryOps;
use betterlite_cache::dual_cache::DualCache;
use betterlite_logging::logging_state::LoggingState;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use serde_json::Number;

use crate::guardrails::callback_caps::traits::{GuardrailCallback, HookOverrides, ProxyCallback};

const CALLBACK_NAME: &str = "AutoRouterBaselineCache";
pub const CONTEXT_KEY: &str = "baseline_cache_context";
pub const OBSERVATION_KEY: &str = "autorouter_baseline_observation";

pub struct AutoRouterBaselineCache(pub Arc<DualCache<LocalMemoryOps>>);

#[async_trait]
impl ProxyCallback for AutoRouterBaselineCache {
    // HookOverrides::default() is this same all-false value, so a body mutant returns the same struct
    #[cfg_attr(test, mutants::skip)]
    fn overrides(&self) -> HookOverrides {
        HookOverrides::default()
    }

    fn class_name(&self) -> &'static str {
        CALLBACK_NAME
    }

    fn is_base_logger(&self) -> bool {
        false
    }

    fn enforces_request_content(&self) -> bool {
        false
    }

    fn use_native_lifecycle_hooks(&self) -> bool {
        false
    }

    fn guardrail(&self) -> Option<&dyn GuardrailCallback> {
        None
    }
}

#[must_use]
pub fn baseline_cache_active(logging: &LoggingState) -> bool {
    matches!(
        logging.model_call_details.get(CONTEXT_KEY),
        Some(Json::Object(_))
    )
}

pub fn invalidate_baseline_cache(logging: &mut LoggingState, reason: &str, _completed: bool) {
    let details = &mut logging.model_call_details;
    let Some(Json::Object(context)) = details.get_mut(CONTEXT_KEY) else {
        return;
    };
    if let Some(observation) = invalidated_capture(context, reason, now_seconds()) {
        details.insert(OBSERVATION_KEY.to_owned(), Json::Text(observation));
    }
}

fn invalidated_capture(context: &mut JsonObject, reason: &str, now: f64) -> Option<String> {
    context.insert("invalidated".to_owned(), Json::Text(reason.to_owned()));
    let Some(Json::Object(mut capture)) = context.get("capture").cloned() else {
        return None;
    };
    let Some(Json::Object(observation)) = capture.get_mut("observation") else {
        return None;
    };
    let Some(Json::Number(started)) = observation.get("started_at") else {
        return None;
    };
    let available_at = Number::from_f64(started.as_f64()?.max(now))?;
    observation.insert("available_at".to_owned(), Json::Number(available_at));
    observation.insert("reason".to_owned(), Json::Text(reason.to_owned()));
    serde_json::to_string(&capture).ok()
}

fn now_seconds() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64()
}

mod tests;
