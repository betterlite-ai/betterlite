use chrono::{DateTime, Utc};

use super::RouterObservations;
use super::counter::CounterError;
use super::keys::{ROUTER_COUNTER_TTL, usage_keys};

#[derive(Debug, Clone, Copy)]
pub struct AsyncFailureEvent<'event> {
    pub call_type: Option<&'event str>,
    pub model_group: Option<&'event str>,
    pub deployment_name: &'event str,
    pub deployment_id: Option<&'event str>,
}

pub fn on_async_failure(
    observations: &RouterObservations<'_>,
    event: &AsyncFailureEvent<'_>,
    now: DateTime<Utc>,
) -> Result<(), CounterError> {
    if event
        .call_type
        .is_some_and(|call_type| matches!(call_type, "retrieve_batch" | "aretrieve_batch"))
    {
        return Ok(());
    }
    // the guard needs a model group before the rpm counter is written
    let (Some(_model_group), Some(deployment_id)) = (event.model_group, event.deployment_id) else {
        return Ok(());
    };
    let keys = usage_keys(deployment_id, event.deployment_name, now);
    observations
        .counters
        .increment(&keys.rpm, 1, ROUTER_COUNTER_TTL)
}
