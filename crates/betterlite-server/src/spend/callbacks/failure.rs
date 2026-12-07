use std::sync::Arc;

use betterlite_interactions::polling::status::{
    is_pollable_interaction, missing_usage_is_expected,
};
use betterlite_logging::langfuse_projections::steering::truthiness;
use betterlite_logging::spend_error::log_spend_error;
use betterlite_logging::spend_metadata::merged_spend_metadata;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;

use super::facts::Facts;
use super::json::{json_text, object_of, text_of};
use super::reservation::release_reservation;
use super::response::CallbackResponse;
use super::tracker::{Context, CostTracker, TrackError};
use crate::spend::failure::fields::metadata_keys;

// The missing-cost branch and the outer catch: release first, then decide whether to report.
pub async fn missing_cost(context: &Context<'_, '_>, facts: &Facts<'_>) -> Result<(), TrackError> {
    if let CallbackResponse::Interaction(response) = &context.call.response
        && response.usage.is_none()
        && missing_usage_is_expected(response)
    {
        if context.tracker.settings.polling.enabled && is_pollable_interaction(response) {
            return Ok(());
        }
        release_reservation(context.tracker.reservations.as_ref(), context.reservation).await?;
        tracing::debug!(
            "Released the budget reservation for an interaction create with no usage that no poll task will settle"
        );
        return Ok(());
    }
    release_reservation(context.tracker.reservations.as_ref(), context.reservation).await?;
    if facts.sl_object.is_none() && skips_without_standard(context.kwargs, context.call_type) {
        tracing::warn!(
            call_type = context.call_type.unwrap_or("unknown"),
            "Cost tracking - skipping, no standard_logging_object"
        );
        return Ok(());
    }
    tracking_failure(context.kwargs, facts.sl_object)
}

fn skips_without_standard(kwargs: &JsonObject, call_type: Option<&str>) -> bool {
    let model_missing = text_of(kwargs.get("model")).is_none_or(str::is_empty);
    let websocket = matches!(call_type, Some("_aresponses_websocket" | "_arealtime"));
    model_missing || websocket
}

fn tracking_failure(kwargs: &JsonObject, sl_object: Option<&JsonObject>) -> Result<(), TrackError> {
    let streaming = matches!(kwargs.get("stream"), Some(Json::Bool(true)));
    let complete = kwargs.contains_key("complete_streaming_response");
    if streaming && !complete {
        return Ok(());
    }
    let debug = match sl_object {
        Some(fields) => match fields.get("response_cost_failure_debug_info") {
            Some(value) if truthiness(value) => json_text(value)?,
            Some(
                Json::Null
                | Json::Bool(_)
                | Json::Number(_)
                | Json::Text(_)
                | Json::List(_)
                | Json::Object(_),
            )
            | None => {
                "response_cost_failure_debug_info is None in standard_logging_object".to_owned()
            }
        },
        None => "standard_logging_object not found".to_owned(),
    };
    let model = text_of(kwargs.get("model")).unwrap_or("None").to_owned();
    Err(TrackError::Tracking { model, debug })
}

pub fn report(tracker: &CostTracker, kwargs: &JsonObject, failure: &TrackError) {
    let model = text_of(kwargs.get("model")).unwrap_or("");
    let call_type = text_of(kwargs.get("call_type")).unwrap_or("");
    let params = object_of(kwargs.get("litellm_params"));
    let chosen = params
        .and_then(|fields| merged_spend_metadata(fields).ok())
        .map_or_else(Vec::new, |metadata| {
            metadata_keys(Some(&Json::Object(metadata)))
        });
    let litellm_metadata = params.and_then(|fields| metadata_keys(fields.get("litellm_metadata")));
    let old_metadata = params.and_then(|fields| metadata_keys(fields.get("metadata")));
    tracing::debug!(
        model,
        call_type,
        chosen_metadata_keys = ?chosen,
        litellm_metadata_keys = ?litellm_metadata,
        old_metadata_keys = ?old_metadata,
        "cost tracking callback failed"
    );
    let message = format!(
        "Error in tracking cost callback - {failure}\n Args to _PROXY_track_cost_callback\n model: {model}\n call_type: {call_type}\n"
    );
    let alerts = Arc::clone(&tracker.alerts);
    let failing_model = model.to_owned();
    let failing_message = message;
    tracker.tasks.spawn(async move {
        alerts
            .failed_tracking(&failing_message, &failing_model)
            .await;
    });
    log_spend_error(
        &tracker.tracebacks,
        &format!("Error in tracking cost callback - {failure}"),
        None,
        None,
    );
}
