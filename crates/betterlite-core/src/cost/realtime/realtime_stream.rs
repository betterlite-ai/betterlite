use betterlite_models::decisions::Json;
use betterlite_models::usage_sum::{Usage, usage_sum};

use super::error::RealtimeCostError;
use super::usage::aggregate_usage;
use super::{Event, RealtimeBilling};

// Ports collect_usage_from_realtime_stream_results: response.done keeps its required type and response keys.
pub fn collect_usage(results: &[Event]) -> Result<Vec<Usage>, RealtimeCostError> {
    let mut usages = Vec::new();
    for event in results {
        let Some(kind) = event.get("type") else {
            return Err(RealtimeCostError::MissingField { field: "type" });
        };
        if !matches!(kind, Json::Text(event_type) if event_type == "response.done") {
            continue;
        }
        let Some(response_value) = event.get("response") else {
            return Err(RealtimeCostError::MissingField { field: "response" });
        };
        let Json::Object(response) = response_value else {
            return Err(RealtimeCostError::Shape {
                field: "response",
                expected: "an object",
            });
        };
        usages.push(aggregate_usage(response.get("usage"))?);
    }
    Ok(usages)
}

// Ports create_logging_realtime_object over the combined usage: a realtime session carries no service tier.
pub fn billing(results: Vec<Event>) -> Result<RealtimeBilling, RealtimeCostError> {
    let usage = usage_sum(&collect_usage(&results)?)?;
    Ok(RealtimeBilling {
        results,
        usage,
        service_tier: None,
    })
}
