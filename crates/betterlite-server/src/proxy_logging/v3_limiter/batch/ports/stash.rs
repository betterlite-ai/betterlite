use crate::proxy_logging::v3_limiter::caches::UsageCachePorts;
use crate::proxy_logging::v3_limiter::scripts::BatchScripts;
use betterlite_core::api::batch_enqueued_reserve::store::BatchEnqueuedReserveError;
use betterlite_core::api::batch_enqueued_reserve::{
    BatchEnqueuedReserveResult, BatchEnqueuedTokenReservation, BatchEnqueuedTokenScope,
    BatchEnqueuedTokenStore,
};
use betterlite_core::api::batch_limit_counters::ports::{BatchCounterStash, BatchEnqueuedSource};
use betterlite_core::api::batch_limit_counters::records::{
    BatchReservationBackend, BatchTpdRefundOperation,
};
use betterlite_core::api::batch_precall::ports::{BatchPrecallStash, BatchTokenApplier};
use betterlite_rate_limit::limiter_records::{ReservationAwareIncrement, ReservationBackend};
use betterlite_rate_limit::request_stash::RequestStashSlot;
use betterlite_rate_limit::token_adjustments::router::apply_reservation_aware_tokens;
use betterlite_rate_limit::token_adjustments::store::{
    TokenAdjustmentError, TokenAdjustments, token_float,
};
use betterlite_redis::cache_primitives::pipeline_increment::IncrementOperation;
use num_traits::ToPrimitive as _;
use std::future::Future;
use std::mem::take;
use std::sync::{Arc, PoisonError};
#[derive(Clone)]
pub struct SlotBatchStash(pub RequestStashSlot);
impl BatchCounterStash for SlotBatchStash {
    fn set_batch_enqueued_reservation(&self, reservation: BatchEnqueuedTokenReservation) {
        let stash = self.0.get_or_create();
        let mut state = stash.state.lock().unwrap_or_else(PoisonError::into_inner);
        state.batch_enqueued_reservation = Some(reservation);
    }
    fn set_batch_tpd_refund_ops(&self, operations: Vec<BatchTpdRefundOperation>) {
        let mut converted = Vec::with_capacity(operations.len());
        for operation in &operations {
            match reservation_aware(operation) {
                Ok(item) => converted.push(item),
                Err(error) => {
                    tracing::error!(%error, "the batch TPD refund amount could not be represented");
                }
            }
        }
        let stash = self.0.get_or_create();
        let mut state = stash.state.lock().unwrap_or_else(PoisonError::into_inner);
        state.batch_tpd_refund_ops = converted;
    }
}
impl BatchPrecallStash for SlotBatchStash {
    fn take_reservation(&self) -> Option<BatchEnqueuedTokenReservation> {
        let stash = self.0.get_or_create();
        let mut state = stash.state.lock().unwrap_or_else(PoisonError::into_inner);
        state.batch_enqueued_reservation.take()
    }
    fn take_refund_operations(&self) -> Vec<BatchTpdRefundOperation> {
        let stash = self.0.get_or_create();
        let mut state = stash.state.lock().unwrap_or_else(PoisonError::into_inner);
        take(&mut state.batch_tpd_refund_ops)
            .into_iter()
            .filter_map(increment_to_operation)
            .collect()
    }
}
fn reservation_aware(
    operation: &BatchTpdRefundOperation,
) -> Result<ReservationAwareIncrement, TokenAdjustmentError> {
    let increment_value = token_float(operation.increment_value)?;
    Ok(ReservationAwareIncrement {
        operation: IncrementOperation {
            key: operation.key.clone(),
            increment_value,
            ttl: Some(operation.ttl),
        },
        window_key: Some(operation.window_key.clone()),
        expected_window_start: Some(operation.expected_window_start.clone()),
        reservation_backend: Some(batch_backend_to_v3(operation.reservation_backend)),
    })
}
fn increment_to_operation(increment: ReservationAwareIncrement) -> Option<BatchTpdRefundOperation> {
    let increment_value = increment.operation.increment_value.to_i64()?;
    let window_key = increment.window_key?;
    let expected_window_start = increment.expected_window_start?;
    let reservation_backend = batch_backend_from_v3(increment.reservation_backend?);
    Some(BatchTpdRefundOperation {
        key: increment.operation.key,
        increment_value,
        ttl: increment.operation.ttl.unwrap_or_default(),
        window_key,
        expected_window_start,
        reservation_backend,
    })
}
const fn batch_backend_to_v3(backend: BatchReservationBackend) -> ReservationBackend {
    match backend {
        BatchReservationBackend::Local => ReservationBackend::Local,
        BatchReservationBackend::Redis => ReservationBackend::Redis,
    }
}
pub(super) const fn batch_backend_from_v3(backend: ReservationBackend) -> BatchReservationBackend {
    match backend {
        ReservationBackend::Local => BatchReservationBackend::Local,
        ReservationBackend::Redis => BatchReservationBackend::Redis,
    }
}
pub struct TokenApplier(pub Arc<TokenAdjustments>);
impl BatchTokenApplier for TokenApplier {
    type Error = TokenAdjustmentError;
    fn apply(
        &self,
        operations: &[BatchTpdRefundOperation],
    ) -> impl Future<Output = Result<(), Self::Error>> + Send {
        let adjustments = Arc::clone(&self.0);
        async move {
            let converted = operations
                .iter()
                .map(reservation_aware)
                .collect::<Result<Vec<_>, _>>()?;
            apply_reservation_aware_tokens(&adjustments, &converted).await
        }
    }
}
#[derive(Clone)]
pub struct SharedReserveStore(pub Arc<BatchEnqueuedTokenStore<BatchScripts, UsageCachePorts>>);
impl BatchEnqueuedSource for SharedReserveStore {
    type Error = BatchEnqueuedReserveError;
    fn reserve_tokens(
        &self,
        tokens: i64,
        scopes: &[BatchEnqueuedTokenScope],
    ) -> impl Future<Output = Result<BatchEnqueuedReserveResult, Self::Error>> + Send {
        let store = Arc::clone(&self.0);
        async move { store.reserve_scopes(tokens, scopes).await }
    }
}
