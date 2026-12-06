use std::sync::Arc;

use axum::Router;
use axum::extract::DefaultBodyLimit;
use axum::routing::post;

use self::flow::{change_password, logout};
use self::state::UiSessionState;
use crate::state::ServerState;

mod error;
mod flow;
mod state;

#[cfg(test)]
mod tests;

pub(crate) const PASSWORD_CHANGE_PATH: &str = "/user/password/change";
pub(crate) const SESSION_LOGOUT_PATH: &str = "/session/logout";

// B1100 registers this router as a stub, so the two owned endpoints are mounted here and nowhere else.
pub(crate) fn routes(state: &Arc<ServerState>) -> Router {
    let sessions = UiSessionState::from_server(state);
    Router::new()
        .route(PASSWORD_CHANGE_PATH, post(change_password))
        .route(SESSION_LOGOUT_PATH, post(logout))
        // the owned decoder enforces the 1 MiB request bound, so axum's 2 MB extractor default would answer first
        .layer(DefaultBodyLimit::disable())
        .with_state(Arc::new(sessions))
}
