use std::sync::Arc;

use async_trait::async_trait;
use betterlite_auth::reservation_settlement::handle::ReservationHandle;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_redis::request_batch::lock;

use crate::api::proxy_endpoint_support::release_parallel_slot;
use crate::api::realtime_websocket_route::RealtimeReleases;
use crate::proxy_logging::state::ProxyLogging;
use crate::spend::settlement::ports::ReservationSettlement;
use crate::spend::settlement::release_then_invalidate;

// B3003's settlement for the budget and B2400's v3 limiter release for the parallel slot
pub(super) struct ServerReleases {
    pub(super) settlement: Arc<dyn ReservationSettlement>,
    pub(super) logging: Arc<ProxyLogging>,
}

#[async_trait]
impl RealtimeReleases for ServerReleases {
    // release_or_invalidate_budget_reservation: a released reservation is already final, and a failed release is stamped so nothing reprocesses it
    #[cfg_attr(test, mutants::skip)]
    async fn release_budget(&self, reservation: &ReservationHandle) {
        if lock(&reservation.0).finalized {
            return;
        }
        release_then_invalidate(
            self.settlement.as_ref(),
            reservation,
            "Failed to release budget reservation; invalidating counters",
        )
        .await;
        lock(&reservation.0).finalized = true;
    }

    // _arelease_max_parallel_requests_on_disconnect: only the v3 handler answers, and its release cannot fail
    #[cfg_attr(test, mutants::skip)]
    async fn release_parallel(&self, key: &UserAPIKeyAuth, call_id: Option<&str>) {
        let limiter = self.logging.parallel_limiter();
        let Ok(()) = release_parallel_slot(&limiter, key, call_id).await;
    }
}
