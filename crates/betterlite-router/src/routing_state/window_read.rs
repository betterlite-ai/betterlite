use rust_decimal::Decimal;
use rust_decimal::prelude::FromPrimitive as _;

use crate::routing_state_store::RoutingStateStore;
use crate::routing_value_store::{RouteKey, RouteValue, RoutingValueStore, StoreRead};

use super::counter::{RouterCounters, local_counter};

// DualCache.async_batch_get_cache: memory answers first, and a window it lacks comes from the shared store and fills memory
pub async fn read_windows(
    counters: &RouterCounters<RoutingStateStore>,
    keys: &[RouteKey],
) -> Vec<Option<i64>> {
    let state = counters.state.as_ref();
    let missing: Vec<RouteKey> = keys
        .iter()
        .filter(|key| matches!(state.local.get(key), Ok(StoreRead::Missing)))
        .cloned()
        .collect();
    if let Some(store) = state.store.as_ref()
        && !missing.is_empty()
    {
        backfill(store, &state.local, &missing).await;
    }
    keys.iter()
        .map(|key| local_counter(state, key.as_ref()))
        .collect()
}

// _apply_batch_get: the store holds each window as the number its INCRBYFLOAT left, kept in memory with memory's own ttl
async fn backfill(store: &RoutingStateStore, local: &RoutingValueStore, missing: &[RouteKey]) {
    let shared = match store.batch_get_json::<f64>(missing).await {
        Ok(observed) => observed.value,
        Err(error) => {
            tracing::warn!(%error, "the shared usage windows are unreadable, so this instance's own counts answer");
            return;
        }
    };
    for (key, stored) in missing.iter().zip(shared) {
        let Some(spend) = stored.and_then(Decimal::from_f64) else {
            continue;
        };
        if let Err(error) = local.set(key, &RouteValue::Spend(spend), None) {
            tracing::warn!(%error, "a shared usage window could not be kept in memory");
        }
    }
}
