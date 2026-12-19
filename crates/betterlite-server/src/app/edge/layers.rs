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
use betterlite_server_base::middleware::budget_release::BudgetReleaseLayer;
use tokio_util::task::TaskTracker;
use tower::{Layer as _, ServiceExt as _};

use crate::state::ServerState;

pub(super) async fn release(
    State(state): State<Arc<ServerState>>,
    request: Request,
    next: Next,
) -> Response {
    // server.rs supplies the tracker it drains on shutdown outside router().
    let tasks = request
        .extensions()
        .get::<TaskTracker>()
        .unwrap_or(&state.auth_key_lookup.tasks);
    let layer = BudgetReleaseLayer {
        releaser: state.shared.budget.releaser(),
        tasks: tasks.clone(),
    };
    let Ok(response) = layer.layer(next).oneshot(request).await;
    response
}
