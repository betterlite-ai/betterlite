use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use crate::cooldown_state::health::HealthSnapshot;
use crate::cooldown_state::record::CooldownRecord;
use crate::routing_read_batch::store::{BatchReadFuture, BatchReadStore};
use crate::routing_value_store::RouteKey;

pub type HealthReadFuture<'store> =
    Pin<Box<dyn Future<Output = Option<HealthSnapshot>> + Send + 'store>>;

pub type CooldownWriteFuture<'store> = Pin<Box<dyn Future<Output = ()> + Send + 'store>>;

pub type HealthWriteFuture<'store> = Pin<Box<dyn Future<Output = ()> + Send + 'store>>;

// the shared tier cooldown records live in: Redis in production, a fake in the tests and the oracle probe
pub trait SharedCooldowns: Send + Sync {
    fn batch_read<'store>(
        &'store self,
        keys: &'store [RouteKey],
    ) -> BatchReadFuture<'store, CooldownRecord>;

    fn write<'store>(
        &'store self,
        key: &'store RouteKey,
        record: &'store CooldownRecord,
        ttl_seconds: f64,
    ) -> CooldownWriteFuture<'store>;
}

// the shared tier the one health snapshot lives in: a miss, a value that does not decode and an open breaker all read as None
pub trait SharedHealth: Send + Sync {
    fn read(&self) -> HealthReadFuture<'_>;

    fn write<'store>(
        &'store self,
        snapshot: &'store HealthSnapshot,
        ttl_seconds: f64,
    ) -> HealthWriteFuture<'store>;
}

// a sized handle over the shared cooldown tier, since a routing read session names its store by type
pub struct SharedHandle(pub Arc<dyn SharedCooldowns>);

impl BatchReadStore for SharedHandle {
    type Value = CooldownRecord;

    fn batch_read<'store>(
        &'store self,
        keys: &'store [RouteKey],
    ) -> BatchReadFuture<'store, CooldownRecord> {
        self.0.batch_read(keys)
    }
}
