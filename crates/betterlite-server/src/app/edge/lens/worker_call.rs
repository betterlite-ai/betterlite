use std::sync::Arc;
use std::time::Duration;

use axum::extract::Request;
use axum::http::StatusCode;
use axum::middleware::Next;
use axum::response::Response;
use betterlite_auth::reservation_settlement::handle::ReservationHandle;
use betterlite_server_base::error_body::json_error;
use betterlite_server_base::middleware::budget_release::slot::ReservationSlot;
use betterlite_server_base::middleware::request_root_paths::RequestRootPath;
use opentelemetry::Context;
use opentelemetry::context::FutureExt as _;
use tokio::time::timeout;

use crate::app::inference::native_compaction::target::LoopbackTarget;

// the model route waits on an analysis call LiteLLM gives 120 s, so the deadline leaves the repository 30 s around it
pub const WORKER_DEADLINE: Duration = Duration::from_secs(150);

// the gateway parts a Lens chat call runs with, since the analysis ports hand the runner only the in-process request
#[derive(Clone)]
pub struct WorkerCall {
    pub target: Option<Arc<LoopbackTarget>>,
    pub root_path: Option<RequestRootPath>,
}

pub async fn bound_worker_call(request: Request, next: Next) -> Response {
    let call = WorkerCall {
        target: request.extensions().get::<Arc<LoopbackTarget>>().cloned(),
        root_path: request.extensions().get::<RequestRootPath>().cloned(),
    };
    // The outer release guard outlives the deadline, including cancellation during the Lens budget write.
    let mut context = Context::current_with_value(call);
    if let Some(slot) = request
        .extensions()
        .get::<ReservationSlot<ReservationHandle>>()
    {
        context = context.with_value(slot.clone());
    }
    let scoped = next.run(request).with_context(context);
    timeout(WORKER_DEADLINE, scoped)
        .await
        .unwrap_or_else(|_elapsed| {
            json_error(
                StatusCode::REQUEST_TIMEOUT,
                "request timed out",
                "invalid_request_error",
                "408",
            )
        })
}
