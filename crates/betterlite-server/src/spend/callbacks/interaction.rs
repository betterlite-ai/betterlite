use betterlite_interactions::poll_settings::PollSettings;
use betterlite_interactions::polling::status::{
    is_pollable_interaction, missing_usage_is_expected,
};
use betterlite_interactions::types::response::InteractionsApiResponse;
use betterlite_models::decisions::Json;

pub const INTERACTION_CALL_TYPES: [&str; 2] = ["create_interaction", "acreate_interaction"];
pub const BATCH_CALL_TYPES: [&str; 3] = ["create_batch", "acreate_batch", "aretrieve_batch"];

// The event's response object as the typed interaction the predicates and the cost pipeline read
#[must_use]
pub fn parse_response(response: &Json) -> Option<InteractionsApiResponse> {
    let text = serde_json::to_string(response).ok()?;
    serde_json::from_str(&text).ok()
}

// _is_unbilled_interaction_response: a typed interaction whose missing usage the status explains
#[must_use]
pub fn is_unbilled(response: &InteractionsApiResponse) -> bool {
    response.usage.is_none() && missing_usage_is_expected(response)
}

// _is_unbilled_in_progress_interaction behind the poll switch: only a queued or in-progress id keeps the reservation
#[must_use]
pub fn is_deferred(response: &InteractionsApiResponse, settings: &PollSettings) -> bool {
    settings.enabled && response.usage.is_none() && is_pollable_interaction(response)
}
