use std::sync::PoisonError;
use std::time::{SystemTime, UNIX_EPOCH};

use betterlite_cache::batch_reads::reserve::{KeyReservation, reserve_key, restore_key};
use betterlite_cache::dual_cache::DEFAULT_BATCH_CACHE_EXPIRY;
use rust_decimal::Decimal;
use rust_decimal::prelude::FromPrimitive as _;

use crate::routing_state_store::RoutingStateStore;
use crate::routing_value_store::{RouteKey, RouteValue, StoreRead};

use super::counter::{RouterCounters, local_counter};
use super::delta::SyncState;

// the windows one batch read asks of the store, with the access time each reservation replaced
struct Reserved {
    keys: Vec<RouteKey>,
    previous: Vec<Option<f64>>,
}

// DualCache.async_batch_get_cache: memory answers first, and a window it lacks comes from the shared store and fills memory
pub async fn read_windows(
    counters: &RouterCounters<RoutingStateStore>,
    keys: &[RouteKey],
) -> Vec<Option<i64>> {
    let state = counters.state.as_ref();
    if let Some(store) = state.store.as_ref() {
        let reserved = reserve(state, keys);
        if !reserved.keys.is_empty() {
            backfill(state, store, &reserved).await;
        }
    }
    keys.iter()
        .map(|key| local_counter(state, key.as_ref()))
        .collect()
}

// _reserve_redis_batch_keys: Router.cache sets no batch expiry, so a window memory lacks is asked of the store once per 10 seconds
fn reserve(state: &SyncState<RoutingStateStore>, keys: &[RouteKey]) -> Reserved {
    // LiteLLM reserves against time.time(), the wall clock in epoch seconds
    let current_time = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0.0_f64, |elapsed| elapsed.as_secs_f64());
    let mut access_times = state
        .shared_reads
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let mut reserved = Reserved {
        keys: Vec::new(),
        previous: Vec::new(),
    };
    let missing = keys
        .iter()
        .filter(|key| matches!(state.local.get(key), Ok(StoreRead::Missing)));
    for key in missing {
        let reservation = reserve_key(
            &mut access_times,
            key.as_ref(),
            current_time,
            DEFAULT_BATCH_CACHE_EXPIRY,
        );
        if let KeyReservation::Due { previous } = reservation {
            reserved.keys.push(key.clone());
            reserved.previous.push(previous);
        }
    }
    drop(access_times);
    reserved
}

// _apply_batch_get: the store holds each window as the number its INCRBYFLOAT left, kept in memory with memory's own ttl
async fn backfill(
    state: &SyncState<RoutingStateStore>,
    store: &RoutingStateStore,
    reserved: &Reserved,
) {
    let shared = match store.batch_get_json::<f64>(&reserved.keys).await {
        Ok(observed) => observed.value,
        Err(error) => {
            // a failed MGET answers its empty fallback; only an open breaker lands here, and LiteLLM rolls back for it
            let mut access_times = state
                .shared_reads
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            for (key, previous) in reserved.keys.iter().zip(&reserved.previous) {
                restore_key(&mut access_times, key.as_ref(), *previous);
            }
            drop(access_times);
            tracing::warn!(%error, "the shared usage windows are unreadable, so this instance's own counts answer");
            return;
        }
    };
    for (key, stored) in reserved.keys.iter().zip(shared) {
        let Some(spend) = stored.and_then(Decimal::from_f64) else {
            continue;
        };
        if let Err(error) = state.local.set(key, &RouteValue::Spend(spend), None) {
            tracing::warn!(%error, "a shared usage window could not be kept in memory");
        }
    }
}
