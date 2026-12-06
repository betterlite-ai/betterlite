use std::mem;

use indexmap::IndexMap;

use super::key::{SessionKey, StateKey};
use super::service::AdaptivePersistence;
use super::store::{AdaptiveStore, SessionValues, StateDelta};

// the aggregator a flush drains; state rows coalesce per key, session rows keep their last snapshot
#[derive(Clone, Copy, Debug)]
pub enum FlushKind {
    State,
    Sessions,
}

// flush_state_to_db drains in sorted order; a failed row is logged and discarded, never retried
pub async fn flush<S>(service: &AdaptivePersistence<S>, kind: FlushKind) -> usize
where
    S: AdaptiveStore,
{
    match kind {
        FlushKind::State => {
            let batch = mem::take(&mut *service.state.lock().await);
            let flushed = batch.len();
            for (key, delta) in sorted_state_rows(batch) {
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
        FlushKind::Sessions => {
            let mut batch = mem::take(&mut *service.sessions.lock().await);
            let flushed = batch.len();
            // SessionKey's derived order is sorted(batch.keys()) on (session_id, router_name, model_name)
            batch.sort_keys();
            for (key, snapshot) in batch {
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
    }
}

// sorted(batch.keys()) compares the tuple of strings, not RequestType's declaration order
fn sorted_state_rows(batch: IndexMap<StateKey, StateDelta>) -> Vec<(StateKey, StateDelta)> {
    let mut drained: Vec<(StateKey, StateDelta)> = batch.into_iter().collect();
    drained.sort_by_cached_key(|(key, _delta)| {
        (
            key.router_name.clone(),
            key.request_type.to_string(),
            key.model_name.clone(),
        )
    });
    drained
}
