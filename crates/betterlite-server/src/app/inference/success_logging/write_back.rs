use std::sync::{Mutex, PoisonError};

use betterlite_logging::logging_state::LoggingState;
use betterlite_models::decisions::Json;
use betterlite_openai::openai_base_config::Object as JsonMap;
use indexmap::IndexMap;

use crate::guardrails::hook_execution::bridge::merge_metadata;

// the two buckets a guardrail records into, the only ones LiteLLM's logging object shares with the request data
const METADATA_BUCKETS: [&str; 2] = ["metadata", "litellm_metadata"];

// the buckets as they stand before a post-call hook runs, so the hook's own edits can be told apart afterwards
pub(crate) fn metadata_snapshot(data: &JsonMap) -> JsonMap {
    let mut buckets = JsonMap::new();
    for key in METADATA_BUCKETS {
        if let Some(bucket) = data.get(key) {
            buckets.insert(key.to_owned(), bucket.clone());
        }
    }
    buckets
}

// LiteLLM's logging object shares the metadata dicts with the request, so a guardrail's entries reach the deferred payload
pub(crate) fn write_back_edits(state: &Mutex<LoggingState>, before: &JsonMap, after: &JsonMap) {
    let mut logging = state.lock().unwrap_or_else(PoisonError::into_inner);
    if let Err(error) = merge_edits(&mut logging.litellm_params, before, after) {
        tracing::warn!(%error, "the guardrail metadata was not written back to the logging state");
    }
    if let Some(Json::Object(call_params)) = logging.model_call_details.get_mut("litellm_params") {
        if let Err(error) = merge_edits(call_params, before, after) {
            tracing::warn!(%error, "the guardrail metadata was not written back to the call details");
        }
    }
}

fn merge_edits(
    params: &mut IndexMap<String, Json>,
    before: &JsonMap,
    after: &JsonMap,
) -> Result<(), serde_json::Error> {
    let mut live = JsonMap::new();
    for key in METADATA_BUCKETS {
        if let Some(bucket) = params.get(key) {
            live.insert(key.to_owned(), serde_json::to_value(bucket)?);
        }
    }
    merge_metadata(&mut live, before, after);
    for (key, bucket) in live {
        params.insert(key, serde_json::from_value(bucket)?);
    }
    Ok(())
}
