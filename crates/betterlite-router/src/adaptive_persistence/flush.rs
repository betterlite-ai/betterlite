use std::collections::BTreeMap;
use std::mem;

use crate::adaptive_feedback::snapshot::PersistableSessionSnapshot;

use super::key::{SessionKey, StateKey};
use super::service::AdaptivePersistence;
use super::store::{AdaptiveStore, SessionValues, StateDelta};

// flush_state_to_db drains in sorted order; a failed row is logged and discarded, never retried
pub async fn flush_state<S>(service: &AdaptivePersistence<S>) -> usize
where
    S: AdaptiveStore,
{
    let batch = mem::take(&mut *service.state.lock().await);
    let flushed = batch.len();
    if batch.is_empty() {
        return 0;
    }
    let mut drained: Vec<(StateKey, StateDelta)> = batch.into_iter().collect();
    // sorted(batch.keys()) compares the tuple of strings, not RequestType's declaration order
    drained.sort_by_cached_key(|(key, _delta)| {
        (
            key.router_name.clone(),
            key.request_type.to_string(),
            key.model_name.clone(),
        )
    });
    for (key, delta) in drained {
        if let Err(error) = service.store.increment_state(&key, delta).await {
            tracing::warn!(
                router = %service.router_name,
                request_type = %key.request_type,
                model = %key.model_name,
                %error,
                "failed to flush the adaptive state row"
            );
        }
    }
    flushed
}

// flush_session_to_db drains the session aggregator and upserts every snapshot in sorted order
pub async fn flush_sessions<S>(service: &AdaptivePersistence<S>) -> usize
where
    S: AdaptiveStore,
{
    let batch = mem::take(&mut *service.sessions.lock().await);
    let flushed = batch.len();
    // SessionKey's derived order is sorted(batch.keys()) on (session_id, router_name, model_name)
    for (key, snapshot) in batch
        .into_iter()
        .collect::<BTreeMap<SessionKey, PersistableSessionSnapshot>>()
    {
        let values = SessionValues::from_snapshot(&snapshot);
        if let Err(error) = service.store.upsert_session(&key, &values).await {
            tracing::warn!(
                router = %service.router_name,
                session_id = %key.session_id,
                model = %key.model_name,
                %error,
                "failed to flush the adaptive session row"
            );
        }
    }
    flushed
}
