use std::collections::BTreeMap;
use std::mem;

use crate::adaptive_feedback::snapshot::PersistableSessionSnapshot;

use super::key::{SessionKey, StateKey};
use super::service::AdaptivePersistence;
use super::store::{AdaptiveStore, SessionValues, StateDelta};

impl<S> AdaptivePersistence<S>
where
    S: AdaptiveStore,
{
    // flush_state_to_db drains in sorted order; a failed row is logged and discarded, never retried
    pub async fn flush_state(&self) -> usize {
        let batch = mem::take(&mut *self.state.lock().await);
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
            if let Err(error) = self.store.increment_state(&key, delta).await {
                tracing::warn!(
                    router = %self.router_name,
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
    pub async fn flush_sessions(&self) -> usize {
        let batch = mem::take(&mut *self.sessions.lock().await);
        let flushed = batch.len();
        // SessionKey's derived order is sorted(batch.keys()) on (session_id, router_name, model_name)
        let ordered: BTreeMap<SessionKey, PersistableSessionSnapshot> = batch.into_iter().collect();
        for (key, snapshot) in ordered {
            let values = SessionValues::from_snapshot(&snapshot);
            if let Err(error) = self.store.upsert_session(&key, &values).await {
                tracing::warn!(
                    router = %self.router_name,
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
