use std::collections::BTreeMap;
use std::future::ready;
use std::sync::{Mutex, PoisonError};

use betterlite_router::cooldown_state::health::HealthSnapshot;
use betterlite_router::cooldown_state::record::CooldownRecord;
use betterlite_router::cooldown_state::shared::{
    CooldownWriteFuture, HealthReadFuture, HealthWriteFuture, SharedCooldowns, SharedHealth,
};
use betterlite_router::routing_read_batch::store::{BatchRead, BatchReadFuture};
use betterlite_router::routing_value_store::RouteKey;

pub(super) struct FakeCooldowns {
    pub(super) records: Mutex<BTreeMap<RouteKey, CooldownRecord>>,
}

impl SharedCooldowns for FakeCooldowns {
    fn batch_read<'store>(
        &'store self,
        keys: &'store [RouteKey],
    ) -> BatchReadFuture<'store, CooldownRecord> {
        Box::pin(async move {
            let records = self.records.lock().unwrap_or_else(PoisonError::into_inner);
            let values = keys.iter().map(|key| records.get(key).cloned()).collect();
            BatchRead {
                values,
                warning: None,
            }
        })
    }

    fn write<'store>(
        &'store self,
        key: &'store RouteKey,
        record: &'store CooldownRecord,
        _ttl_seconds: f64,
    ) -> CooldownWriteFuture<'store> {
        Box::pin(async move {
            self.records
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .insert(key.clone(), record.clone());
        })
    }
}

pub(super) struct FakeHealth {
    pub(super) snapshot: Mutex<Option<HealthSnapshot>>,
}

impl SharedHealth for FakeHealth {
    fn read(&self) -> HealthReadFuture<'_> {
        Box::pin(async move {
            self.snapshot
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clone()
        })
    }

    fn write<'store>(
        &'store self,
        snapshot: &'store HealthSnapshot,
        _ttl_seconds: f64,
    ) -> HealthWriteFuture<'store> {
        // the fake stores at the call, since nothing in the probe runs between the call and its await
        *self.snapshot.lock().unwrap_or_else(PoisonError::into_inner) = Some(snapshot.clone());
        Box::pin(ready(()))
    }
}
