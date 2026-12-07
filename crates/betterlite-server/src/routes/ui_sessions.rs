use std::sync::Arc;

use axum::Router;
use axum::extract::{DefaultBodyLimit, Extension, State};
use axum::routing::post;

use self::flow::{SessionCall, change_password, invoke};
use self::state::UiSessionState;
use crate::auth::auth_identity::AuthContext;
use crate::state::ServerState;

mod error;
mod flow;
mod state;

mod tests;

pub(crate) const PASSWORD_CHANGE_PATH: &str = "/user/password/change";
pub(crate) const SESSION_LOGOUT_PATH: &str = "/session/logout";

// B1100 registers this router as a stub, so the two owned endpoints are mounted here and nowhere else.
pub(crate) fn routes(server: &Arc<ServerState>) -> Router {
    let sessions = UiSessionState::from_server(server);
    Router::new()
        .route(PASSWORD_CHANGE_PATH, post(change_password))
        // POST /session/logout: no body or key selector, so the token comes only from the authenticated caller.
        .route(
            SESSION_LOGOUT_PATH,
            post(
                |State(state): State<Arc<UiSessionState>>,
                 Extension(context): Extension<AuthContext>| async move {
                    invoke(&state, &context, SessionCall::Logout).await
                },
            ),
        )
        // the owned decoder enforces the 1 MiB request bound, so axum's 2 MB extractor default would answer first
        .layer(DefaultBodyLimit::disable())
        .with_state(Arc::new(sessions))
}
