use std::sync::{Arc, PoisonError};

use async_stream::stream;
use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::header::CONTENT_TYPE;
use axum::middleware::Next;
use axum::response::Response;
use betterlite_auth::reservation_settlement::handle::ReservationHandle;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_proxy::agent_endpoints::a2a_stream::MEDIA_TYPE;
use betterlite_proxy::agent_endpoints::a2a_stream::keepalive::PING;
use betterlite_server_base::auth_context::AuthContext;
use betterlite_server_base::middleware::budget_release::slot::ReservationSlot;
use betterlite_server_management::management_effects::wrapper::default_management_auth;
use futures_util::StreamExt as _;
use tokio_util::task::TaskTracker;

use crate::app::inference::shared_stream_ports::PerStreamHooks;
use crate::app::inference::shared_stream_ports::release::ProxyReservationRelease;
use crate::app::pass_through::routes::deps::HeldReservation;
use crate::budget_services::BudgetReleaser;
use crate::shared_stream::ports::ReservationRelease as _;
use crate::spend::settlement::ports::ReservationSettlement;

pub(super) struct StreamBudget {
    pub(super) settlement: Arc<dyn ReservationSettlement>,
    pub(super) releaser: Arc<BudgetReleaser>,
    pub(super) tracker: TaskTracker,
}

struct Pending {
    held: HeldReservation,
    key: UserAPIKeyAuth,
    budget: Arc<StreamBudget>,
    waiting: bool,
}

// The generator starts on first poll. The response owns the reservation even if the body is never polled.
pub(super) async fn hold_for_stream(
    State((budget, hooks)): State<(Arc<StreamBudget>, Arc<PerStreamHooks>)>,
    request: Request,
    next: Next,
) -> Response {
    let extensions = request.extensions();
    let slot = extensions
        .get::<ReservationSlot<ReservationHandle>>()
        .cloned();
    let caller = extensions
        .get::<AuthContext>()
        .and_then(|auth| auth.principal.source_key.0.clone());
    let response = next.run(request).await;
    if response
        .headers()
        .get(CONTENT_TYPE)
        .is_none_or(|value| value != MEDIA_TYPE)
    {
        return response;
    }
    hooks.prepare().await;
    let Some(slot) = slot else {
        return response;
    };
    let Ok(key) = default_management_auth(caller.as_ref()) else {
        return response;
    };
    let Some(handle) = slot.0.lock().unwrap_or_else(PoisonError::into_inner).take() else {
        return response;
    };
    let held = HeldReservation {
        handle: Some(handle),
        releaser: Arc::clone(&budget.releaser),
        tasks: budget.tracker.clone(),
    };
    let pending = Pending {
        held,
        key,
        budget,
        waiting: true,
    };
    response.map(|body| pending.attach(body))
}

impl Pending {
    fn attach(mut self, body: Body) -> Body {
        let mut frames = body.into_data_stream();
        Body::from_stream(stream! {
            while let Some(frame) = frames.next().await {
                if frame.as_ref().is_ok_and(|bytes| bytes.as_ref() != PING.as_bytes()) {
                    self.waiting = false;
                }
                yield frame;
            }
            self.waiting = false;
        })
    }
}

impl Drop for Pending {
    fn drop(&mut self) {
        if self.waiting {
            let port = ProxyReservationRelease {
                settlement: Arc::clone(&self.budget.settlement),
                tracker: self.budget.tracker.clone(),
                reservation: self.held.handle.take(),
            };
            port.release_on_cancel(&self.key);
        }
    }
}
