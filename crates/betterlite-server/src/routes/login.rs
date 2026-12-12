use crate::state::ServerState;
use axum::Router;
use axum::routing::post;
use std::sync::Arc;

mod admin;
mod handler;
mod redis;
mod session;
mod state;
mod tests;

pub(crate) fn routes(server: &Arc<ServerState>) -> Router {
    let state = Arc::new(state::LoginState::build(server));
    Router::new()
        .route("/login", post(handler::handle))
        .route("/v2/login", post(handler::handle))
        .route("/v3/login", post(handler::handle))
        .route("/v3/login/exchange", post(handler::handle))
        .with_state(state)
}
