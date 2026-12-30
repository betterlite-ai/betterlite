use betterlite_core::caching::hit_callbacks::context::CACHING_DETAILS;
use betterlite_logging::logging_state::LoggingState;
use betterlite_logging::logging_streams::duration::DURATION_KEY;
use betterlite_logging::spend_metadata::merged_spend_metadata;
use betterlite_models::call_helpers::response_metadata::epoch_seconds;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use chrono::DateTime;

use super::{number, text};

// What the logging object holds for the call, or what a fresh Logging object holds when there is none
pub(super) struct Logged {
    pub(super) call_id: Option<String>,
    pub(super) received_at: Option<f64>,
    pub(super) windows: Option<Json>,
    pub(super) cache_hit: bool,
    pub(super) cache_read_ms: Option<f64>,
    pub(super) llm_api_ms: Option<f64>,
    pub(super) callback_ms: f64,
    pub(super) message_copy_ms: Option<f64>,
    pub(super) api_call_start: Option<f64>,
}

impl Logged {
    pub(super) fn from_state(state: &LoggingState) -> Self {
        let details = &state.model_call_details;
        let (received_at, windows) = timing_metadata(&state.litellm_params);
        Self {
            call_id: Some(state.litellm_call_id.clone()),
            received_at,
            windows,
            cache_hit: matches!(details.get("cache_hit"), Some(Json::Bool(true))),
            cache_read_ms: cache_read(details),
            llm_api_ms: number(details.get(DURATION_KEY)),
            callback_ms: state.callback_duration_ms,
            message_copy_ms: Some(state.message_copy_duration_ms),
            api_call_start: call_start(details),
        }
    }

    pub(super) fn from_request(request: &JsonObject) -> Self {
        let (received_at, windows) = timing_metadata(request);
        Self {
            call_id: text(request.get("litellm_call_id")).map(str::to_owned),
            received_at,
            windows,
            cache_hit: false,
            cache_read_ms: None,
            llm_api_ms: None,
            callback_ms: 0.0_f64,
            message_copy_ms: None,
            api_call_start: None,
        }
    }
}

// get_litellm_metadata_from_kwargs' litellm_received_at, stamped as epoch seconds, and llm_api_timing_windows
fn timing_metadata(params: &JsonObject) -> (Option<f64>, Option<Json>) {
    let metadata = merged_spend_metadata(params)
        .inspect_err(|error| tracing::debug!(%error, "the call's metadata could not be read"))
        .unwrap_or_default();
    let windows = metadata.get("llm_api_timing_windows").cloned();
    (number(metadata.get("litellm_received_at")), windows)
}

// caching_details' cache_duration_ms, read only when its cache_hit is True
fn cache_read(details: &JsonObject) -> Option<f64> {
    let Some(Json::Object(caching)) = details.get(CACHING_DETAILS) else {
        return None;
    };
    if !matches!(caching.get("cache_hit"), Some(Json::Bool(true))) {
        return None;
    }
    number(caching.get("cache_duration_ms"))
}

fn call_start(details: &JsonObject) -> Option<f64> {
    let Some(Json::Text(stamp)) = details.get("api_call_start_time") else {
        return None;
    };
    let started = DateTime::parse_from_rfc3339(stamp).ok()?;
    let [seconds] = epoch_seconds([started]);
    Some(seconds)
}
