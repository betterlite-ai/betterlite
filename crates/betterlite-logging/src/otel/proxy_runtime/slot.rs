#![expect(
    clippy::disallowed_types,
    reason = "tokio's task_local macro keeps its slot in a thread-local RefCell; that is the runtime's storage, not a borrow-checked value of ours"
)]

use std::future::Future;
use std::sync::{Arc, Mutex, MutexGuard};

use opentelemetry::Context;
use opentelemetry::context::FutureExt as _;
use opentelemetry::trace::TraceContextExt as _;
use tokio::sync::OnceCell;
use tokio::task_local;

use crate::otel::config::destination::OtelDestination;
use crate::otel::plumbing::context::context_slots::{AnchoredSpan, RequestTraceContext};

task_local! {
    pub(crate) static ACTIVE_REQUEST_SLOT: Arc<RequestSlot>;
}

// litellm.integrations.otel.plumbing.context: the root span and tenant destinations a request task carries into the tasks it hands work to
#[derive(Default)]
pub struct RequestSlot {
    trace: Mutex<RequestTraceContext>,
    live_root: Mutex<Context>,
    sealed: OnceCell<Context>,
}

impl RequestSlot {
    fn logging_context(&self) -> Option<Context> {
        self.sealed.get().cloned().or_else(|| {
            let root = self.live_root().clone();
            root.has_active_span().then_some(root)
        })
    }

    pub(crate) fn trace(&self) -> MutexGuard<'_, RequestTraceContext> {
        match self.trace.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        }
    }

    pub(crate) fn live_root(&self) -> MutexGuard<'_, Context> {
        match self.live_root.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        }
    }
}

// An excluded HTTP route has authenticated baggage even though the instrumentor never opened a span.
pub fn seal_logging_context(context: Context) {
    if let Ok(slot) = ACTIVE_REQUEST_SLOT.try_with(Arc::clone) {
        let _first = slot.sealed.set(context);
    }
}

// litellm.integrations.otel.plumbing.context.set_request_root_span: an invalid anchor never replaces a good one, and the live Context that carries the span follows only when the anchor took
pub fn anchor_request_root(span: AnchoredSpan, live: Context) {
    if !span.context.is_valid() {
        return;
    }
    if let Ok(slot) = ACTIVE_REQUEST_SLOT.try_with(Arc::clone) {
        slot.trace().anchor_request_root(span);
        *slot.live_root() = live;
    }
}

// litellm.integrations.otel.plumbing.context.set_request_destinations
pub fn set_destinations(destinations: Vec<OtelDestination>) {
    if let Ok(slot) = ACTIVE_REQUEST_SLOT.try_with(Arc::clone) {
        slot.trace().destinations = destinations;
    }
}

// A persistent session can run many messages. LoggingState must capture a distinct slot for each one.
pub async fn enter_message_slot<F>(
    trace: RequestTraceContext,
    live: Context,
    future: F,
) -> F::Output
where
    F: Future,
{
    let slot = Arc::new(RequestSlot {
        trace: Mutex::new(trace),
        live_root: Mutex::new(live.clone()),
        sealed: OnceCell::new(),
    });
    enter_request_slot(Some(slot), future.with_context(live)).await
}

// litellm.integrations.otel.plumbing.context's ContextVars ride the request task; a nested scope joins the outer slot the way betterlite-redis's batch scope does
pub async fn request_slot_scope<F>(future: F) -> (Arc<RequestSlot>, F::Output)
where
    F: Future,
{
    if let Ok(outer) = ACTIVE_REQUEST_SLOT.try_with(Arc::clone) {
        return (outer, future.await);
    }
    let slot = Arc::new(RequestSlot::default());
    let output = enter_request_slot(Some(Arc::clone(&slot)), future).await;
    (slot, output)
}

// a task_local does not follow tokio::spawn, so the handlers re-enter the slot LoggingState captured; no slot runs the future exactly as an SDK call would
pub async fn enter_request_slot<F>(slot: Option<Arc<RequestSlot>>, future: F) -> F::Output
where
    F: Future,
{
    match slot {
        Some(active) => {
            let sealed = active.logging_context();
            let scoped = ACTIVE_REQUEST_SLOT.scope(active, future);
            if let Some(context) = sealed {
                scoped.with_context(context).await
            } else {
                scoped.await
            }
        }
        None => future.await,
    }
}

// the sync handlers' half of enter_request_slot, through the task_local's sync_scope
pub fn enter_request_slot_sync<T, F>(slot: Option<Arc<RequestSlot>>, body: F) -> T
where
    F: FnOnce() -> T,
{
    match slot {
        Some(active) => {
            let _guard = active.logging_context().map(Context::attach);
            ACTIVE_REQUEST_SLOT.sync_scope(active, body)
        }
        None => body(),
    }
}
