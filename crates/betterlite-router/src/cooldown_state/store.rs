use std::sync::Arc;

use crate::cooldown_state::record::CooldownRecord;
use crate::cooldown_state::shared::{CooldownWriteFuture, SharedCooldowns};
use crate::routing_read_batch::store::{BatchRead, BatchReadFuture, batch_read_outcome};
use crate::routing_state_store::RoutingStateStore;
use crate::routing_value_store::RouteKey;

// the shared tier over the routing state store: every cooldown record is one JSON value under its own key
pub struct StoreCooldowns {
    pub store: Option<Arc<RoutingStateStore>>,
}

impl SharedCooldowns for StoreCooldowns {
    fn batch_read<'store>(
        &'store self,
        keys: &'store [RouteKey],
    ) -> BatchReadFuture<'store, CooldownRecord> {
        Box::pin(async move {
            match &self.store {
                None => BatchRead::<CooldownRecord> {
                    values: (0..keys.len()).map(|_| None).collect(),
                    warning: None,
                },
                Some(store) => {
                    let outcome = store.batch_get_json::<CooldownRecord>(keys).await;
                    batch_read_outcome(keys.len(), outcome)
                }
            }
        })
    }

    fn write<'store>(
        &'store self,
        key: &'store RouteKey,
        record: &'store CooldownRecord,
        ttl_seconds: f64,
    ) -> CooldownWriteFuture<'store> {
        Box::pin(async move {
            let Some(store) = &self.store else {
                return;
            };
            if let Err(error) = store.set_json(key, record, Some(ttl_seconds)).await {
                tracing::warn!(%error, key = key.as_ref(), "the shared cooldown write failed");
            }
        })
    }
}
