pub(super) mod billable;
pub(super) mod cors;
pub mod error_map;
pub(super) mod metrics;
pub(super) mod server_span;
mod tests;

use std::sync::Arc;

use axum::extract::{Request, State};
use axum::middleware::Next;
use axum::response::Response;
use betterlite_auth::reservation_settlement::handle::ReservationHandle;
use betterlite_server_base::middleware::budget_release::BudgetReleaseLayer;
use betterlite_server_base::middleware::budget_release::slot::ReservationSlot;
use tokio_util::task::TaskTracker;
use tower::{Layer as _, Service as _};

use crate::state::ServerState;

pub(super) async fn release(
    State(state): State<Arc<ServerState>>,
    request: Request,
    next: Next,
) -> Response {
    let extensions = request.extensions();
    // An enclosing release layer already owns this request's reservation and cleanup.
    if extensions
        .get::<ReservationSlot<ReservationHandle>>()
        .is_some()
    {
        return next.run(request).await;
    }
    // server.rs supplies the tracker it drains on shutdown outside router().
    let tasks = extensions
        .get::<TaskTracker>()
        .unwrap_or(&state.auth_key_lookup.tasks);
    let layer = BudgetReleaseLayer {
        releaser: state.shared.budget.releaser(),
        tasks: tasks.clone(),
    };
    // Axum has already polled Next for readiness. Only retain the response future.
    let serving = layer.layer(next).call(request);
    let Ok(response) = serving.await;
    response
}
