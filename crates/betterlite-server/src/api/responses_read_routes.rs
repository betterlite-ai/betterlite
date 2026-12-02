pub mod error;
pub mod handler;
pub mod policy;
pub mod processor;
pub mod state;

#[cfg(test)]
mod tests;

use std::sync::Arc;

use axum::Router;

use crate::state::ServerState;

// B1100 mounts this once from routes/responses_read.rs; the handler module owns the twelve registrations
pub(crate) fn routes(state: &Arc<ServerState>) -> Router {
    handler::router(Arc::new(state::ResponsesReadState::from_server(state)))
}
