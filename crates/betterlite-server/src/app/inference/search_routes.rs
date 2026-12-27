pub mod access;
pub mod decisions;
mod dispatch;
mod pipeline;
mod provider;
mod tests;
pub mod tools;

use std::sync::Arc;

use axum::Router;
use betterlite_config::tls::TlsPolicy;
use betterlite_context::core_settings::CoreSettings;
use betterlite_http::proxy::pool::ClientPool;
use betterlite_server_ops::search_call_routes;
use betterlite_server_ops::search_call_routes::ports::{SearchCallState, SearchTeamLookup};

use self::access::{SearchGrantChecks, ServerTeams};
use self::decisions::decisions_router;
use self::pipeline::SearchSteps;
use self::provider::SearchClient;
use self::tools::RouterSearchTools;
use super::pre_call::pre_call_step;
use super::router_calls::RouterCalls;
use super::router_routing::router_routing;
use crate::state::ServerState;

pub(super) fn routes(state: &Arc<ServerState>, calls: &RouterCalls) -> Router {
    let teams = Arc::new(ServerTeams {
        server: Arc::clone(state),
    });
    let search = search_router(state, calls, teams);
    search.merge(decisions_router(state, calls))
}

fn search_router(
    state: &Arc<ServerState>,
    calls: &RouterCalls,
    teams: Arc<dyn SearchTeamLookup>,
) -> Router {
    let shared = &state.shared;
    let client = SearchClient {
        server: Arc::clone(state),
        pool: ClientPool::new(1, shared.client.limits),
        tls: TlsPolicy::resolve(&state.config, &shared.environment, None),
        settings: CoreSettings::load(&state.config, &shared.environment),
    };
    search_call_routes::routes(SearchCallState {
        source: Arc::new(RouterSearchTools {
            router: Arc::clone(&shared.router),
        }),
        checks: Arc::new(SearchGrantChecks),
        teams: Arc::clone(&teams),
        pipeline: Arc::new(SearchSteps {
            teams,
            step: pre_call_step(state),
            client: Arc::new(client),
            completion: Arc::clone(&calls.completion),
            routing: router_routing(
                "asearch",
                Arc::clone(&shared.router),
                Arc::clone(&calls.generic),
            ),
        }),
    })
}
