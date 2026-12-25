use std::sync::Arc;

use async_trait::async_trait;
use betterlite_auth::reservation_settlement::handle::ReservationHandle;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_redis::request_batch::lock;

use crate::api::proxy_endpoint_support::release_parallel_slot;
use crate::api::realtime_websocket_route::RealtimeReleases;
use crate::proxy_logging::state::ProxyLogging;
use crate::spend::settlement::ports::ReservationSettlement;

// B3003's settlement for the budget and B2400's v3 limiter release for the parallel slot
pub(super) struct ServerReleases {
    pub(super) settlement: Arc<dyn ReservationSettlement>,
    pub(super) logging: Arc<ProxyLogging>,
}

#[async_trait]
impl RealtimeReleases for ServerReleases {
    // release_or_invalidate_budget_reservation: a failed release drops the reserved counters and finalizes the reservation
    #[cfg_attr(test, mutants::skip)]
    async fn release_budget(&self, reservation: &ReservationHandle) {
        if lock(&reservation.0).finalized {
            return;
        }
        let Err(error) = self.settlement.release(reservation).await else {
            return;
        };
        tracing::error!(%error, "Failed to release budget reservation; invalidating counters");
        if let Err(invalidation) = self.settlement.invalidate(reservation).await {
            tracing::error!(
                error = %invalidation,
                "Failed to invalidate budget reservation counters after release failed"
            );
        }
        lock(&reservation.0).finalized = true;
    }

    // _arelease_max_parallel_requests_on_disconnect: only the v3 handler answers, and its release cannot fail
    #[cfg_attr(test, mutants::skip)]
    async fn release_parallel(&self, key: &UserAPIKeyAuth, call_id: Option<&str>) {
        let limiter = self.logging.parallel_limiter();
        let Ok(()) = release_parallel_slot(&limiter, key, call_id).await;
    }
}
