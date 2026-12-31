mod accounting;
pub mod error;
pub(crate) mod events;
pub mod hooks;
pub mod lookup;
mod reservation;
pub mod runtime;
pub mod send;
pub mod state;
pub mod stream;
mod tests;

use std::sync::Arc;

use axum::Router;
use axum::middleware::from_fn_with_state;
use betterlite_server_mcp::agent_endpoints::a2a_routes;
use betterlite_server_mcp::agent_endpoints::a2a_routes::A2aRouteState;

use self::reservation::{StreamBudget, hold_for_stream};
use self::state::{ServerA2a, route_state};
use crate::state::ServerState;

// B8589's card and invoke routes over the state built once here; LiteLLM loads them lazily, betterlite at startup
#[must_use]
pub fn routes(state: &Arc<ServerState>) -> Router {
    let budget = StreamBudget {
        settlement: state.shared.budget.settlement(),
        releaser: state.shared.budget.releaser(),
        tracker: state.shared.http.tracker.clone(),
    };
    routes_with_budget(state, budget)
}

fn routes_with_budget(state: &Arc<ServerState>, budget: StreamBudget) -> Router {
    match route_state(state) {
        Ok(built) => mounted(built, budget),
        Err(error) => {
            tracing::error!(%error, "cannot build the A2A agent routes");
            Router::new()
        }
    }
}

fn mounted(built: A2aRouteState<ServerA2a>, budget: StreamBudget) -> Router {
    let streams = (Arc::new(budget), Arc::clone(&built.generator.hooks));
    a2a_routes::routes(built).route_layer(from_fn_with_state(streams, hold_for_stream))
}
