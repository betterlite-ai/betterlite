use std::sync::Arc;

use async_stream::stream;
use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::header::CONTENT_TYPE;
use axum::middleware::Next;
use axum::response::Response;
use betterlite_auth::reservation_settlement::handle::ReservationHandle;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_proxy::agent_endpoints::a2a_stream::{MEDIA_TYPE, keepalive::PING};
use betterlite_redis::request_batch::lock;
use betterlite_server_base::middleware::budget_release::slot::ReservationSlot;
use betterlite_server_mcp::agent_endpoints::a2a_routes::stream_hooks::StreamKey;
use futures_util::StreamExt as _;
use opentelemetry::{Context, context::FutureExt as _};
use tokio::sync::OnceCell;
use tokio_util::task::TaskTracker;

use super::setup::Setup;
use crate::app::inference::chat_stream::ProxySlotRelease;
use crate::app::inference::shared_stream_ports::release::ProxyReservationRelease;
use crate::app::pass_through::routes::deps::HeldReservation;
use crate::budget_services::BudgetReleaser;
use crate::proxy_logging::state::ProxyLogging;
use crate::shared_stream::ports::ReservationRelease as _;
use crate::spend::settlement::ports::ReservationSettlement;
use crate::stream_cleanup::ports::SlotRelease as _;

pub(super) struct StreamBudget {
    pub(super) logging: Arc<ProxyLogging>,
    pub(super) settlement: Arc<dyn ReservationSettlement>,
    pub(super) releaser: Arc<BudgetReleaser>,
    pub(super) tracker: TaskTracker,
}

struct Pending {
    held: HeldReservation,
    stream: StreamKey<UserAPIKeyAuth>,
    settlement: Arc<dyn ReservationSettlement>,
    admitted: Arc<OnceCell<(String, UserAPIKeyAuth)>>,
    logging: Option<Arc<ProxyLogging>>,
    waiting: bool,
}

pub(super) async fn hold_for_stream(
    State(budget): State<Arc<StreamBudget>>,
    mut request: Request,
    next: Next,
) -> Response {
    let slot = request
        .extensions()
        .get::<ReservationSlot<ReservationHandle>>()
        .cloned();
    let setup = Setup::default();
    let mut pending = Pending {
        held: HeldReservation {
            handle: None,
            releaser: Arc::clone(&budget.releaser),
            tasks: budget.tracker.clone(),
        },
        stream: StreamKey(Arc::default()),
        settlement: Arc::clone(&budget.settlement),
        admitted: Arc::clone(&setup.admitted),
        logging: Some(Arc::clone(&budget.logging)),
        waiting: false,
    };
    request.extensions_mut().insert(pending.stream.clone());
    let context = Context::current_with_value(setup);
    let response = next.run(request).with_context(context).await;
    if pending.stream.0.initialized() {
        pending.held.handle = slot.and_then(|held| lock(&held.0).take());
        pending.waiting = true;
        return response.map(|body| pending.attach(body));
    }
    // A prebuilt invalid-params frame has no generator or post-call hook to release its admission.
    let media = response.headers().get(CONTENT_TYPE);
    if response.status().is_success() && media.is_none_or(|value| value != MEDIA_TYPE) {
        pending.logging = None;
    }
    response
}

impl Pending {
    fn attach(mut self, body: Body) -> Body {
        let mut frames = body.into_data_stream();
        Body::from_stream(stream! {
            // The lazy generator takes ownership of limiter cleanup on its first poll.
            drop(self.logging.take());
            while let Some(frame) = frames.next().await {
                self.waiting &= frame.as_deref().ok() == Some(PING.as_bytes());
                yield frame;
            }
            self.waiting = false;
        })
    }
}

impl Drop for Pending {
    fn drop(&mut self) {
        if let (Some(logging), Some((id, key))) = (self.logging.take(), self.admitted.get()) {
            let release = ProxySlotRelease {
                logging,
                call_id: id.clone(),
            };
            let caller = key.clone();
            drop(self.held.tasks.spawn(async move {
                if let Err(error) = release.release_on_disconnect(&caller).await {
                    tracing::error!(%error, "A2A limiter cleanup failed");
                }
            }));
        }
        if self.waiting
            && let Some(key) = self.stream.0.get()
        {
            let port = ProxyReservationRelease {
                settlement: Arc::clone(&self.settlement),
                tracker: self.held.tasks.clone(),
                reservation: self.held.handle.take(),
            };
            port.release_on_cancel(key);
        }
    }
}
