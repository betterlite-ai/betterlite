use std::sync::Arc;

use betterlite_auth::reservation_settlement::adjust::AdjustmentMode;
use betterlite_auth::reservation_settlement::handle::ReservationHandle;
use betterlite_auth::reservation_settlement::reconcile::ReservationFinality;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_redis::request_batch::lock;
use tokio_util::task::TaskTracker;

use crate::shared_stream::ports::ReservationRelease;
use crate::spend::settlement::ports::ReservationSettlement;

// release_budget_reservation_on_cancel on the server's tracker, which shutdown drains, since the generator's Drop starts it
pub(crate) struct ProxyReservationRelease {
    pub(crate) settlement: Arc<dyn ReservationSettlement>,
    pub(crate) tracker: TaskTracker,
    // the request's reservation; a request auth reserved nothing for has none
    pub(crate) reservation: Option<ReservationHandle>,
}

impl ReservationRelease<UserAPIKeyAuth> for ProxyReservationRelease {
    fn release_on_cancel(&self, _key: &UserAPIKeyAuth) {
        let Some(reservation) = self.reservation.clone() else {
            return;
        };
        let settlement = Arc::clone(&self.settlement);
        drop(self.tracker.spawn(async move {
            // the call already went out, so a cancel settles to the input cost; a finalized reservation is left alone
            let input_cost = lock(&reservation.0).input_cost;
            let settled = settlement
                .reconcile(
                    &reservation,
                    input_cost,
                    ReservationFinality::Finalize,
                    AdjustmentMode::Apply,
                )
                .await;
            if let Err(error) = settled {
                tracing::error!("budget reservation release on cancel failed: {error}");
            }
        }));
    }
}
