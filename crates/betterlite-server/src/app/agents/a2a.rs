mod accounting;
pub mod error;
pub mod hooks;
pub mod lookup;
pub mod runtime;
pub mod send;
pub mod state;
pub mod stream;
mod tests;

use std::sync::Arc;

use axum::Router;
use betterlite_server_mcp::agent_endpoints::a2a_routes;

use self::state::route_state;
use crate::state::ServerState;

// B8589's card and invoke routes over the state built once here; LiteLLM loads them lazily, betterlite at startup
#[must_use]
pub fn routes(state: &Arc<ServerState>) -> Router {
    match route_state(state) {
        Ok(built) => a2a_routes::routes(built),
        Err(error) => {
            tracing::error!(%error, "cannot build the A2A agent routes");
            Router::new()
        }
    }
}
