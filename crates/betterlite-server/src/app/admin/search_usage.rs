use std::sync::Arc;

use axum::Router;
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::search_tools::registry::SearchToolRegistry;
use betterlite_http::proxy::pool::ClientPool;
use betterlite_redis::config_sync::publish::redis_config_change_publisher;
use betterlite_server_mcp::search_tool_refresh::{RouterSearchRefresh, SearchRefreshError};
use betterlite_server_mcp::search_tool_routes::routes;
use betterlite_server_mcp::search_tool_routes::state::{
    PortFuture, SearchToolDatabase, SearchToolPorts, SearchToolState,
};
use chrono::Utc;

use self::catalog::ProviderNames;
use self::search::ProviderSearch;
use self::table::SharedSearchTools;
use self::teams::CentralTeams;
use crate::state::ServerState;

mod catalog;
mod search;
mod table;
mod teams;
mod tests;

// the connection test resolves one TLS policy over one outbound proxy, so it needs one client
const POOL_CAPACITY: usize = 1;

// the routes take a sized refresh, and the shared one is the object sync the binary crate installed
struct SharedRefresh {
    sync: Arc<dyn RouterSearchRefresh>,
}

impl RouterSearchRefresh for SharedRefresh {
    fn refresh(&self) -> PortFuture<'_, (), SearchRefreshError> {
        self.sync.refresh()
    }
}

pub(crate) const PATHS: [&str; 5] = [
    "/search_tools",
    "/search_tools/list",
    "/search_tools/test_connection",
    "/search_tools/ui/available_providers",
    "/search_tools/{search_tool_id}",
];

pub(crate) fn mount_search_usage(router: Router, state: &Arc<ServerState>) -> Router {
    let shared = &state.shared;
    let model_sync = &shared.model_sync;
    let database = shared.db.as_ref().map(|db| SearchToolDatabase {
        table: SharedSearchTools {
            db: Arc::clone(db),
            availability: Arc::new(Availability::default()),
            publish: redis_config_change_publisher(shared.redis.usage.clone()),
        },
        reconnect: shared.db_reconnect.clone(),
        registry: SearchToolRegistry { now: Utc::now },
    });
    let ports = SearchToolPorts {
        config: Arc::clone(&model_sync.search_tools),
        teams: Arc::new(CentralTeams {
            state: Arc::clone(state),
        }),
        search: Arc::new(ProviderSearch {
            state: Arc::clone(state),
            pool: ClientPool::new(POOL_CAPACITY, shared.http.limits),
        }),
        catalog: Arc::new(ProviderNames),
    };
    let search_tools = SearchToolState {
        database,
        refresh: Arc::new(SharedRefresh {
            sync: Arc::clone(&model_sync.search_refresh),
        }),
        ports: Arc::new(ports),
    };
    router.merge(routes(search_tools))
}
