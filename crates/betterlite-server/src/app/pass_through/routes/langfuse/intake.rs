use std::ops::ControlFlow;
use std::pin::pin;
use std::sync::Arc;
use std::time::Duration;

use axum::extract::{Request, State};
use axum::http::StatusCode;
use axum::middleware::Next;
use axum::response::{IntoResponse as _, Response};
use futures_util::FutureExt as _;
use futures_util::future::{BoxFuture, Either, select};
use tokio::runtime::Handle;
use tokio::sync::{Notify, Semaphore};
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

use crate::error_body::json_error;

#[derive(Clone)]
pub(super) struct Workers {
    pub(super) tasks: TaskTracker,
    pub(super) slots: Arc<Semaphore>,
}

// The handler calls both credential ports synchronously between auth and relay.
// Pause its future at those two boundaries so only that work occupies a blocking thread.
#[derive(Default)]
pub(super) struct Phases {
    pub(super) credentials: Boundary,
    pub(super) relay: Boundary,
}

#[derive(Default)]
pub(super) struct Boundary {
    arrived: Notify,
    resume: Notify,
}

type Route = BoxFuture<'static, Response>;

impl Boundary {
    pub(super) async fn pause(&self) {
        self.arrived.notify_one();
        self.resume.notified().await;
    }

    async fn drive(&self, route: Route) -> ControlFlow<Response, Route> {
        match select(route, pin!(self.arrived.notified())).await {
            Either::Left((reply, _)) => ControlFlow::Break(reply),
            Either::Right(((), pending)) => ControlFlow::Continue(pending),
        }
    }
}

pub(super) async fn run(
    State(workers): State<Workers>,
    mut request: Request,
    next: Next,
) -> Response {
    let phases = Arc::new(Phases::default());
    request.extensions_mut().insert(Arc::clone(&phases));
    let intake = phases.credentials.drive(next.run(request).boxed());
    let route = match timeout(Duration::from_secs(30), intake).await {
        Ok(ControlFlow::Break(reply)) => return reply,
        Ok(ControlFlow::Continue(pending)) => pending,
        Err(_elapsed) => {
            return json_error(
                StatusCode::REQUEST_TIMEOUT,
                "request timed out",
                "invalid_request_error",
                "408",
            );
        }
    };
    resolve(workers, phases, route).await
}

async fn resolve(workers: Workers, phases: Arc<Phases>, route: Route) -> Response {
    let Ok(slot) = workers.slots.try_acquire_owned() else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    if workers.tasks.is_closed() {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    }
    let stop = CancellationToken::new();
    let _cancel = stop.clone().drop_guard();
    let worker = Arc::clone(&phases);
    let work = workers.tasks.spawn_blocking(move || {
        let _slot = slot;
        worker.credentials.resume.notify_one();
        Handle::current().block_on(stop.run_until_cancelled(worker.relay.drive(route)))
    });
    match timeout(Duration::from_secs(4), work).await {
        Ok(Ok(Some(ControlFlow::Continue(pending)))) => {
            // Only a live caller can start forwarding, even if a slow manager returns after timeout.
            phases.relay.resume.notify_one();
            pending.await
        }
        Ok(Ok(Some(ControlFlow::Break(reply)))) => reply,
        Ok(Ok(None)) | Err(_) => StatusCode::GATEWAY_TIMEOUT.into_response(),
        Ok(Err(error)) => {
            tracing::error!(
                panicked = error.is_panic(),
                "Langfuse credential worker failed"
            );
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}
