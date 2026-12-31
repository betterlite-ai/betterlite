use std::sync::{Arc, PoisonError};

use async_stream::stream;
use axum::body::Body;
use axum::extract::{Request, State};
use axum::middleware::Next;
use axum::response::Response;
use betterlite_auth::reservation_settlement::handle::ReservationHandle;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_proxy::agent_endpoints::a2a_stream::keepalive::PING;
use betterlite_server_base::middleware::budget_release::slot::ReservationSlot;
use betterlite_server_mcp::agent_endpoints::a2a_routes::stream_hooks::StreamKey;
use futures_util::StreamExt as _;
use opentelemetry::{Context, context::FutureExt as _};
use tokio::sync::OnceCell;
use tokio_util::task::TaskTracker;

use super::setup::Setup;
use crate::app::inference::shared_stream_ports::PerStreamHooks;
use crate::app::inference::shared_stream_ports::release::ProxyReservationRelease;
use crate::app::pass_through::routes::deps::HeldReservation;
use crate::budget_services::BudgetReleaser;
use crate::shared_stream::ports::ReservationRelease as _;
use crate::spend::settlement::ports::ReservationSettlement;
use crate::sse_data_generator::types::{CleanupOutcome, StreamCleanup as _};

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

// Until the handler or generator takes over, dropping the request must settle its pre-call admission.
struct PendingSetup<'request> {
    admitted: Arc<OnceCell<(String, UserAPIKeyAuth)>>,
    hooks: Option<&'request PerStreamHooks>,
}

impl Drop for PendingSetup<'_> {
    fn drop(&mut self) {
        if let (Some(hooks), Some((id, key))) = (self.hooks, self.admitted.get()) {
            let field = ("litellm_call_id".to_owned(), Json::Text(id.clone()));
            hooks.finalize(CleanupOutcome {
                request: None,
                request_data: JsonObject::from([field]),
                key: key.clone(),
                response: None,
                stream_completed: false,
                client_disconnected: true,
            });
        }
    }
}

// The generator starts on first poll. The response owns the reservation even if the body is never polled.
pub(super) async fn hold_for_stream(
    State((budget, hooks)): State<(Arc<StreamBudget>, Arc<PerStreamHooks>)>,
    mut request: Request,
    next: Next,
) -> Response {
    let slot = request
        .extensions()
        .get::<ReservationSlot<ReservationHandle>>()
        .cloned();
    let stream = Arc::new(OnceCell::new());
    request
        .extensions_mut()
        .insert(StreamKey::<UserAPIKeyAuth>(Arc::clone(&stream)));
    let setup = Setup::default();
    let mut guard = PendingSetup {
        admitted: Arc::clone(&setup.admitted),
        hooks: Some(hooks.as_ref()),
    };
    let context = Context::current_with_value(setup);
    let response = next.run(request).with_context(context).await;
    let result = if let Some(key) = stream.get() {
        hooks.prepare().await;
        hand_over(response, slot.as_ref(), key.clone(), budget)
    } else {
        response
    };
    guard.hooks = None;
    result
}

fn hand_over(
    response: Response,
    slot: Option<&ReservationSlot<ReservationHandle>>,
    key: UserAPIKeyAuth,
    budget: Arc<StreamBudget>,
) -> Response {
    let taken = slot.and_then(|held| held.0.lock().unwrap_or_else(PoisonError::into_inner).take());
    let Some(handle) = taken else {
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
                // an error frame ends the body through the failure branch, not as a cancellation
                self.observe(frame.as_deref().ok());
                yield frame;
            }
            self.observe(None);
        })
    }

    fn observe(&mut self, frame: Option<&[u8]>) {
        if frame != Some(PING.as_bytes()) {
            self.waiting = false;
        }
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
