use crate::state::ServerState;
use axum::{Router, routing::post};
use std::sync::Arc;

mod effects;
mod errors;
mod events;
mod http;
mod policy;
mod run;
mod services;

#[cfg_attr(test, mutants::skip)]
pub(crate) fn routes(state: &Arc<ServerState>) -> Router {
    Router::new()
        .route("/key/bulk_update", post(http::handle))
        .route("/team/key/bulk_update", post(http::handle))
        .with_state(Arc::clone(state))
}
