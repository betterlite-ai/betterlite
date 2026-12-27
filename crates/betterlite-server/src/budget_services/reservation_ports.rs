use std::collections::BTreeSet;
use std::sync::Arc;

use async_trait::async_trait;
use betterlite_auth::reservation_admission::engine::{Admission, AdmissionRequest, admit};
use betterlite_auth::reservation_admission::error::AdmissionError;
use betterlite_auth::reservation_request::ports::{
    ReservationAdmission, ReservationLeases, ReservationSettlement,
};
use betterlite_auth::reservation_settlement::backend::SpendCounterBackend;
use betterlite_auth::reservation_settlement::counters::ScopeHold;
use betterlite_auth::reservation_settlement::entry::ReservationEntry;
use betterlite_auth::reservation_settlement::release::release_entries_best_effort;
use betterlite_auth::spend_counter_batch::scope::SpendCounterScope;
use betterlite_auth::spend_reseed::rows::SpendCounterRows;
use betterlite_auth::spend_writes::SpendCounterWrites;
use betterlite_auth::spend_writes::ttl::refresh_spend_counter_ttl;
use betterlite_cache::backend::memory::MemoryCacheOps;
use betterlite_cache::dual_cache::DualCache;
use betterlite_db::spend_rows::rows::SpendCounterRows as DbSpendCounterRows;
use betterlite_redis::redis_cache::RedisCache;
use rust_decimal::Decimal;

use super::cache::redis_tier;
use super::reservation::SpendCounterEngine;

pub(crate) mod validation;

// the reservation's counter operations over the one engine; each request opens its own batch scope and Redis read
pub trait ReservationBackend: ReservationLeases {
    fn open(&self) -> Box<dyn RequestCounters>;
}

// B3004's admission and B3003's scope and release over one request's scope, and the Redis TTL its lease renews to
pub trait RequestCounters: ReservationAdmission + ReservationSettlement {
    fn redis_default_ttl(&self) -> Option<i64>;
}

// one request's batch scope and the Redis tier read when the request opened it, beside the engine's writes
struct ScopedCounters<Memory, Rows>
where
    Memory: MemoryCacheOps + 'static,
    Rows: SpendCounterRows + DbSpendCounterRows + 'static,
{
    writes: SpendCounterWrites<DualCache<Memory>, Rows>,
    scope: Arc<SpendCounterScope>,
    redis: Option<Arc<RedisCache>>,
}

impl<Memory, Rows> ScopedCounters<Memory, Rows>
where
    Memory: MemoryCacheOps + 'static,
    Rows: SpendCounterRows + DbSpendCounterRows + 'static,
{
    // admit and release read through the scope enter_scope opened, so the batch serves their reads
    fn backend(&self) -> SpendCounterBackend<'_, DualCache<Memory>, Rows> {
        SpendCounterBackend {
            writes: &self.writes,
            scope: self.scope.as_ref(),
            redis: self.redis.as_ref(),
        }
    }
}

#[async_trait]
impl<Memory, Rows> ReservationAdmission for ScopedCounters<Memory, Rows>
where
    Memory: MemoryCacheOps + 'static,
    Rows: SpendCounterRows + DbSpendCounterRows + 'static,
{
    async fn admit(
        &self,
        request: &AdmissionRequest<'_>,
        applied_entries: &mut Vec<ReservationEntry>,
    ) -> Result<Admission, AdmissionError> {
        admit(&self.backend(), request, applied_entries).await
    }
}

#[async_trait]
impl<Memory, Rows> ReservationSettlement for ScopedCounters<Memory, Rows>
where
    Memory: MemoryCacheOps + 'static,
    Rows: SpendCounterRows + DbSpendCounterRows + 'static,
{
    // The guard must borrow the request's scope directly because the backend view is temporary.
    fn enter_scope(&self, counter_keys: &BTreeSet<String>) -> Box<dyn ScopeHold + Send + '_> {
        Box::new(self.scope.enter(self.redis.as_ref(), counter_keys))
    }

    async fn release_entries(
        &self,
        entries: &mut [ReservationEntry],
        default_reserved_cost: Decimal,
    ) {
        release_entries_best_effort(&self.backend(), entries, default_reserved_cost).await;
    }
}

impl<Memory, Rows> RequestCounters for ScopedCounters<Memory, Rows>
where
    Memory: MemoryCacheOps + 'static,
    Rows: SpendCounterRows + DbSpendCounterRows + 'static,
{
    fn redis_default_ttl(&self) -> Option<i64> {
        self.redis.as_ref().map(|redis| redis.default_ttl)
    }
}

impl<Memory, Rows> ReservationBackend for SpendCounterEngine<Memory, Rows>
where
    Memory: MemoryCacheOps + 'static,
    Rows: SpendCounterRows + DbSpendCounterRows + 'static,
{
    // LiteLLM reads spend_counter_cache.redis_cache when the reservation is made, and B8377 attaches Redis after startup
    fn open(&self) -> Box<dyn RequestCounters> {
        let scope = Arc::new(SpendCounterScope::default());
        // A resize rereads the open batch, so the engine's pipeline must record its increments in that same batch.
        let writes = SpendCounterWrites {
            layers: Arc::clone(&self.writes.layers),
            batch: Arc::<SpendCounterScope>::clone(&scope),
            reseed: Arc::clone(&self.writes.reseed),
            sources: Arc::clone(&self.writes.sources),
        };
        Box::new(ScopedCounters {
            writes,
            scope,
            redis: redis_tier(self.writes.layers.as_ref()),
        })
    }
}

#[async_trait]
impl<Memory, Rows> ReservationLeases for SpendCounterEngine<Memory, Rows>
where
    Memory: MemoryCacheOps + 'static,
    Rows: SpendCounterRows + DbSpendCounterRows + 'static,
{
    // the answer only says whether the key still existed, and the renewal keeps its own schedule either way
    async fn refresh(&self, counter_key: &str) {
        let _existed = refresh_spend_counter_ttl(self.writes.as_ref(), counter_key).await;
    }
}

mod tests;
