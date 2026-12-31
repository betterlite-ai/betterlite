use std::sync::Arc;

use async_stream::stream;
use axum::body::Body;
use axum::extract::{Request, State};
use axum::middleware::Next;
use axum::response::Response;
use betterlite_auth::reservation_settlement::handle::ReservationHandle;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_proxy::agent_endpoints::a2a_stream::keepalive::PING;
use betterlite_redis::request_batch::lock;
use betterlite_server_base::middleware::budget_release::slot::ReservationSlot;
use betterlite_server_mcp::agent_endpoints::a2a_routes::stream_hooks::StreamKey;
use futures_util::StreamExt as _;
use opentelemetry::{Context, context::FutureExt as _};
use tokio::task::JoinHandle;
use tokio_util::task::TaskTracker;

use super::setup::Setup;
use crate::app::inference::chat_stream::ProxySlotRelease;
use crate::app::inference::shared_stream_ports::PerStreamHooks;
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
    setup: Arc<Setup>,
    logging: Option<Arc<ProxyLogging>>,
    waiting: bool,
}

pub(super) async fn hold_for_stream(
    State((budget, hooks)): State<(Arc<StreamBudget>, Arc<PerStreamHooks>)>,
    mut request: Request,
    next: Next,
) -> Response {
    let slot = request
        .extensions()
        .get::<ReservationSlot<ReservationHandle>>()
        .cloned();
    let mut pending = Pending {
        held: HeldReservation {
            handle: None,
            releaser: Arc::clone(&budget.releaser),
            tasks: budget.tracker.clone(),
        },
        stream: StreamKey(Arc::default()),
        settlement: Arc::clone(&budget.settlement),
        setup: Arc::default(),
        logging: Some(Arc::clone(&budget.logging)),
        waiting: false,
    };
    request.extensions_mut().insert(pending.stream.clone());
    request.extensions_mut().insert(pending.setup.hook.clone());
    let context = Context::current_with_value(Arc::clone(&pending.setup));
    let response = next.run(request).with_context(context).await;
    if pending.stream.0.initialized() {
        hooks.prepare().await;
        pending.held.handle = slot.and_then(|held| lock(&held.0).take());
        pending.waiting = true;
        return response.map(|body| pending.attach(body));
    }
    if pending.setup.deferred.initialized() {
        pending.logging = None;
    } else {
        pending.finish().await;
    }
    response
}

impl Pending {
    // Pre-call lends the logging state to HookLog until all its callbacks have returned.
    fn release(&mut self) -> Option<JoinHandle<()>> {
        let logging = self.logging.take()?;
        let caller = self.setup.key.get()?.clone();
        let call_id = self.setup.call_id.get().cloned().or_else(|| {
            lock(&self.setup.hook.0)
                .take()
                .map(|state| state.litellm_call_id)
        })?;
        let logged = lock(&self.setup.logged).take();
        let release = ProxySlotRelease { logging, call_id };
        Some(self.held.tasks.spawn(async move {
            // V3's success logger reads the stashed reservation before this release removes it.
            if let Some(dispatch) = logged
                && let Err(error) = dispatch.await
            {
                tracing::error!(%error, "A2A success log task failed");
            }
            if let Err(error) = release.release_on_disconnect(&caller).await {
                tracing::error!(%error, "A2A limiter cleanup failed");
            }
        }))
    }

    async fn finish(&mut self) {
        if let Some(task) = self.release()
            && let Err(error) = task.await
        {
            tracing::error!(%error, "A2A limiter task failed");
        }
    }

    fn attach(mut self, body: Body) -> Body {
        let mut frames = body.into_data_stream();
        let context = Context::current_with_value(Arc::clone(&self.setup));
        Body::from_stream(stream! {
            // The generator handles disconnects after the first poll. Normal EOF has no such hook.
            let admission = self.logging.take();
            while let Some(frame) = frames.next().with_context(context.clone()).await {
                self.waiting &= frame.as_deref().ok() == Some(PING.as_bytes());
                yield frame;
            }
            self.waiting = false;
            self.logging = admission;
            // A queued success log can outlast the body, so its release must not hold the stream open.
            if lock(&self.setup.logged).is_some() {
                drop(self.release());
            } else {
                self.finish().await;
            }
        })
    }
}

impl Drop for Pending {
    fn drop(&mut self) {
        drop(self.release());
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
