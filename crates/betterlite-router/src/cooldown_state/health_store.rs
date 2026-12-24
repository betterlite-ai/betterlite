use std::slice::from_ref;
use std::sync::Arc;

use crate::cooldown_state::health::{CACHE_KEY, HealthSnapshot};
use crate::cooldown_state::shared::{HealthReadFuture, HealthWriteFuture, SharedHealth};
use crate::routing_state_store::RoutingStateStore;
use crate::routing_value_store::RouteKey;

// the shared tier over the routing state store: the one snapshot is a JSON value under health::CACHE_KEY
pub struct StoreHealth {
    pub store: Option<Arc<RoutingStateStore>>,
}

impl SharedHealth for StoreHealth {
    fn read(&self) -> HealthReadFuture<'_> {
        Box::pin(async move {
            let store = self.store.as_ref()?;
            let key = RouteKey(CACHE_KEY.to_owned());
            // the store answers a failed read as a miss and only an open breaker as an error, which LiteLLM's read also turns into None
            let observed = store
                .batch_get_json::<HealthSnapshot>(from_ref(&key))
                .await
                .ok()?;
            observed.value.into_iter().next().flatten()
        })
    }

    fn write<'store>(
        &'store self,
        snapshot: &'store HealthSnapshot,
        ttl_seconds: f64,
    ) -> HealthWriteFuture<'store> {
        Box::pin(async move {
            let Some(store) = &self.store else {
                return;
            };
            let key = RouteKey(CACHE_KEY.to_owned());
            // DualCache swallows a failed Redis set, so the snapshot stays in the memory tier alone
            if let Err(error) = store.set_json(&key, snapshot, Some(ttl_seconds)).await {
                tracing::warn!(%error, "the shared health snapshot write failed");
            }
        })
    }
}
