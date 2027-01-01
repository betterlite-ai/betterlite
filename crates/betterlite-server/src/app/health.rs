use std::future::{Ready, ready};
use std::sync::Arc;

use axum::Json;
use axum::Router;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse as _, Response};
use axum::routing::get;
use serde::Serialize;

use crate::routes::with_request_timeout;
use crate::state::ServerState;

mod tests;

#[cfg_attr(test, mutants::skip)]
pub fn mount(router: Router, state: &Arc<ServerState>) -> Router {
    state
        .health
        .routes(state)
        .into_iter()
        .fold(router, Router::merge)
}

pub fn mount_public(router: Router, state: &Arc<ServerState>) -> Router {
    let health = Router::new()
        .route("/health/liveliness", get(health_liveliness))
        .route("/health/liveness", get(health_liveliness))
        .with_state(Arc::clone(state));
    router.merge(with_request_timeout(health))
}

async fn health_liveliness(State(state): State<Arc<ServerState>>) -> Response {
    if state.shared.shutdown.is_shutting_down() {
        return shutdown_health_response();
    }
    Json("I'm alive!").into_response()
}

fn shutdown_health_response() -> Response {
    let body = ShutdownBody {
        status: "shutting_down",
    };
    (StatusCode::SERVICE_UNAVAILABLE, Json(body)).into_response()
}

#[derive(Serialize)]
struct ShutdownBody {
    status: &'static str,
}

#[cfg_attr(test, mutants::skip)]
pub fn start(state: &Arc<ServerState>) -> Ready<()> {
    state.health.start(&state.config);
    ready(())
}
