use axum::http::request::Parts;
use betterlite_auth::reservation_settlement::error::SettlementError;
use betterlite_auth::reservation_settlement::handle::ReservationHandle;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_core::api::realtime_contracts::close::CloseFrame;
use betterlite_core::api::realtime_websocket_route::Cleanup;
use betterlite_server_base::middleware::budget_release::slot::ReservationSlot;
use std::sync::{Arc, PoisonError};

use crate::api::proxy_endpoint_support::release_parallel_slot;
use crate::state::ServerState;

pub(super) struct Resources {
    pub(super) key: UserAPIKeyAuth,
    pub(super) pending: Option<Cleanup>,
    pub(super) call_id: Option<String>,
    server: Arc<ServerState>,
    reservation: Option<ReservationHandle>,
}

impl Resources {
    pub(super) fn take(server: &Arc<ServerState>, key: UserAPIKeyAuth, parts: &Parts) -> Self {
        // The HTTP response ends at upgrade. Its release layer must leave settlement to the session.
        let reservation = parts
            .extensions
            .get::<ReservationSlot<ReservationHandle>>()
            .and_then(|slot| slot.0.lock().unwrap_or_else(PoisonError::into_inner).take());
        Self {
            key,
            server: Arc::clone(server),
            reservation,
            call_id: None,
            pending: Some(Cleanup::Unlogged),
        }
    }

    pub(super) async fn reject(&mut self, close: CloseFrame) {
        // Before accept there is no socket to send the close on. The client sees only a 403.
        tracing::debug!(code = close.code, "Realtime upgrade refused");
        self.finish(Cleanup::Unlogged).await;
    }

    pub(super) async fn finish(&mut self, cleanup: Cleanup) {
        self.pending = None;
        release(
            &self.server,
            &self.key,
            self.reservation.as_ref(),
            self.call_id.as_deref(),
            cleanup,
        )
        .await;
    }
}

impl Drop for Resources {
    fn drop(&mut self) {
        let Some(cleanup) = self.pending.take() else {
            return;
        };
        let server = Arc::clone(&self.server);
        let reservation = self.reservation.take();
        let key = self.key.clone();
        let call_id = self.call_id.take();
        let _release = self.server.shared.http.tracker.spawn(async move {
            release(
                &server,
                &key,
                reservation.as_ref(),
                call_id.as_deref(),
                cleanup,
            )
            .await;
        });
    }
}

async fn release(
    server: &ServerState,
    key: &UserAPIKeyAuth,
    reservation: Option<&ReservationHandle>,
    call_id: Option<&str>,
    cleanup: Cleanup,
) {
    let budget = async {
        if let Some(handle) = reservation {
            let settlement = server.shared.budget.settlement();
            if let Err(error) = settlement.release(handle).await {
                tracing::error!(%error,"Failed to release realtime budget reservation");
                settlement.invalidate(handle).await?;
            }
        }
        Ok::<(), SettlementError>(())
    };
    let parallel = async {
        let limiter = server.shared.proxy_logging.parallel_limiter();
        let Ok(()) = release_parallel_slot(&limiter, key, call_id).await;
        Ok(())
    };
    if let Err(error) = cleanup.run(budget, parallel).await {
        tracing::error!(%error,"Failed to invalidate realtime reservation counters");
    }
}
