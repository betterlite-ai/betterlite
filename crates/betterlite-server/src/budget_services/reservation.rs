use std::sync::Arc;

use async_trait::async_trait;
use betterlite_auth::auth_key_budgets::spend::{SpendReadError, SpendReadFailure};
use betterlite_auth::current_spend::{
    CurrentSpend, CurrentSpendError, SpendQuery, WindowDescriptors,
};
use betterlite_auth::reservation_settlement::adjust::AdjustmentMode;
use betterlite_auth::reservation_settlement::backend::SpendCounterBackend;
use betterlite_auth::reservation_settlement::error::SettlementError;
use betterlite_auth::reservation_settlement::handle::ReservationHandle;
use betterlite_auth::reservation_settlement::reconcile::{
    ReservationFinality, reconcile_budget_reservation,
};
use betterlite_auth::reservation_settlement::release::{
    invalidate_reservation_keys, release_budget_reservation, release_unbound_reservation,
};
use betterlite_auth::spend_counter_batch::scope::SpendCounterScope;
use betterlite_auth::spend_reads::batch::NoSpendBatch;
use betterlite_auth::spend_reseed::cache::dual::ReseedCacheError;
use betterlite_auth::spend_reseed::reseed::CoalescedError;
use betterlite_auth::spend_reseed::rows::SpendCounterRows;
use betterlite_auth::spend_writes::SpendCounterWrites;
use betterlite_auth::spend_writes::error::{LayersError, SpendWriteError};
use betterlite_auth::spend_writes::increment::increment_spend_counter;
use betterlite_cache::backend::memory::MemoryCacheOps;
use betterlite_cache::dual_cache::DualCache;
use betterlite_db::spend_rows::rows::SpendCounterRows as DbSpendCounterRows;
use betterlite_redis::request_batch::lock;
use betterlite_server_base::middleware::budget_release::ReservationReleaser;
use rust_decimal::Decimal;

use super::cache::redis_tier;
use crate::shadow_eval_job_loading::attempt::{SpendCounter, SpendFuture};
use crate::shadow_evaluation::pipeline::{JobSpendFuture, JobSpendReader};
use crate::spend::settlement::ports::ReservationSettlement;

// B3003 over the one spend counter cache, reached by the releaser, the settlement port and the shadow job spend pair
pub(crate) struct SpendCounterEngine<Memory, Rows>
where
    Memory: MemoryCacheOps + 'static,
    Rows: SpendCounterRows + DbSpendCounterRows + 'static,
{
    pub(crate) writes: Arc<SpendCounterWrites<DualCache<Memory>, Rows>>,
}

// the release port's calls, so each one runs over its own fresh scope and backend
enum SettlementCall {
    Release,
    Invalidate,
    Unbound,
}

async fn settle<Memory, Rows>(
    engine: &SpendCounterEngine<Memory, Rows>,
    reservation: &ReservationHandle,
    call: SettlementCall,
) -> Result<(), SettlementError>
where
    Memory: MemoryCacheOps + 'static,
    Rows: SpendCounterRows + DbSpendCounterRows + 'static,
{
    let scope = SpendCounterScope::default();
    let redis = redis_tier(engine.writes.layers.as_ref());
    let counters = SpendCounterBackend {
        writes: engine.writes.as_ref(),
        scope: &scope,
        redis: redis.as_ref(),
    };
    match call {
        SettlementCall::Release => release_budget_reservation(&counters, reservation).await,
        SettlementCall::Invalidate => {
            invalidate_reservation_keys(&counters, reservation).await;
            Ok(())
        }
        SettlementCall::Unbound => {
            // release_unbound_budget_reservation decides itself whether a logging callback owns the reservation
            release_unbound_reservation(&counters, reservation).await;
            Ok(())
        }
    }
}

#[async_trait]
impl<Memory, Rows> ReservationSettlement for SpendCounterEngine<Memory, Rows>
where
    Memory: MemoryCacheOps + 'static,
    Rows: SpendCounterRows + DbSpendCounterRows + 'static,
{
    async fn reconcile(
        &self,
        reservation: &ReservationHandle,
        actual_cost: Decimal,
        finality: ReservationFinality,
        mode: AdjustmentMode,
    ) -> Result<(), SettlementError> {
        let scope = SpendCounterScope::default();
        let redis = redis_tier(self.writes.layers.as_ref());
        let counters = SpendCounterBackend {
            writes: self.writes.as_ref(),
            scope: &scope,
            redis: redis.as_ref(),
        };
        // a Defer reconcile hands its pending increments to the request coordinator B1719, and this port carries no channel for them
        let _pending =
            reconcile_budget_reservation(&counters, reservation, actual_cost, finality, mode)
                .await?;
        Ok(())
    }

    async fn release(&self, reservation: &ReservationHandle) -> Result<(), SettlementError> {
        settle(self, reservation, SettlementCall::Release).await
    }

    async fn invalidate(&self, reservation: &ReservationHandle) -> Result<(), SettlementError> {
        settle(self, reservation, SettlementCall::Invalidate).await
    }
}

#[async_trait]
impl<Memory, Rows> ReservationReleaser for SpendCounterEngine<Memory, Rows>
where
    Memory: MemoryCacheOps + 'static,
    Rows: SpendCounterRows + DbSpendCounterRows + 'static,
{
    type Reservation = ReservationHandle;
    type Error = SettlementError;

    async fn release(&self, reservation: &ReservationHandle) -> Result<(), SettlementError> {
        settle(self, reservation, SettlementCall::Unbound).await
    }
}

impl<Memory, Rows> JobSpendReader for SpendCounterEngine<Memory, Rows>
where
    Memory: MemoryCacheOps + 'static,
    Rows: SpendCounterRows + DbSpendCounterRows + 'static,
{
    fn read_spend<'reader>(
        &'reader self,
        counter_key: &'reader str,
        fallback_spend: Decimal,
        max_budget: Decimal,
    ) -> JobSpendFuture<'reader> {
        Box::pin(async move {
            let batch = NoSpendBatch;
            let spend = CurrentSpend {
                cache: self.writes.layers.as_ref(),
                batch: &batch,
                reseed: self.writes.reseed.as_ref(),
                fail_closed_budget_enforcement: false,
            };
            let query = SpendQuery {
                counter_key,
                fallback_spend,
                max_budget: Some(max_budget),
                window: WindowDescriptors {
                    entity_type: None,
                    entity_id: None,
                    duration: None,
                    start: None,
                },
                fallback_authoritative: false,
            };
            spend
                .get_current_spend(&query)
                .await
                .map_err(spend_read_error)
        })
    }
}

impl<Memory, Rows> SpendCounter for SpendCounterEngine<Memory, Rows>
where
    Memory: MemoryCacheOps + 'static,
    Rows: SpendCounterRows + DbSpendCounterRows + 'static,
{
    type Error = SpendWriteError;

    fn add_spend<'counter>(
        &'counter self,
        counter_key: &'counter str,
        cost: Decimal,
    ) -> SpendFuture<'counter, (), SpendWriteError> {
        Box::pin(async move {
            let _counted = increment_spend_counter(self.writes.as_ref(), counter_key, cost).await?;
            Ok(())
        })
    }
}

pub(super) fn spend_read_error(error: CurrentSpendError<ReseedCacheError>) -> SpendReadError {
    match error {
        CurrentSpendError::Unverifiable { counter_key } => {
            CurrentSpendError::Unverifiable { counter_key }
        }
        CurrentSpendError::Cache(source) => CurrentSpendError::Cache(SpendReadFailure {
            message: source.to_string(),
        }),
        CurrentSpendError::Value(source) => CurrentSpendError::Value(source),
        CurrentSpendError::Batch(source) => CurrentSpendError::Batch(source),
        CurrentSpendError::Reseed(source) => match source {
            CoalescedError::Cache(cache_error) => CurrentSpendError::Cache(SpendReadFailure {
                message: cache_error.to_string(),
            }),
            CoalescedError::Spend(spend_error) => CurrentSpendError::Value(spend_error),
            CoalescedError::Batch(batch_error) => CurrentSpendError::Batch(batch_error),
        },
    }
}

// no settlement backend was supplied: a reservation that still carries spend cannot be settled, so it is refused
pub(crate) struct NoSettlement;

// a finalized reservation is not absent: invalidate still drops its counter keys, so only an empty handle may pass
fn reject_unsettled(handle: &ReservationHandle) -> Result<(), SettlementError> {
    let state = lock(&handle.0);
    if state.entries.is_empty() && state.reserved_cost == Decimal::ZERO {
        return Ok(());
    }
    drop(state);
    Err(SettlementError::Write(SpendWriteError::from(
        LayersError::Unavailable,
    )))
}

#[async_trait]
impl ReservationSettlement for NoSettlement {
    async fn reconcile(
        &self,
        reservation: &ReservationHandle,
        _actual_cost: Decimal,
        _finality: ReservationFinality,
        _mode: AdjustmentMode,
    ) -> Result<(), SettlementError> {
        reject_unsettled(reservation)
    }

    async fn release(&self, reservation: &ReservationHandle) -> Result<(), SettlementError> {
        reject_unsettled(reservation)
    }

    async fn invalidate(&self, reservation: &ReservationHandle) -> Result<(), SettlementError> {
        reject_unsettled(reservation)
    }
}

#[async_trait]
impl ReservationReleaser for NoSettlement {
    type Reservation = ReservationHandle;
    type Error = SettlementError;

    async fn release(&self, reservation: &ReservationHandle) -> Result<(), SettlementError> {
        reject_unsettled(reservation)
    }
}
