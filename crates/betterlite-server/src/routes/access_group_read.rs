use std::collections::BTreeMap;
use std::sync::Arc;

use axum::Router;
use betterlite_auth::agent_registry::AgentRegistry;
use betterlite_db::database_replica::availability::Availability;
use betterlite_server_management::access_group_read::database::PostgresAccessGroupRead;
use betterlite_server_management::access_group_read::http::{
    AccessGroupReadState, routes as mount,
};
use betterlite_server_management::access_group_read::names::{
    DisplayNames, PostgresDisplayNameStore,
};

use crate::app::spend::cli_writer_store;
use crate::state::ServerState;

#[cfg_attr(test, mutants::skip)]
pub(crate) fn routes(state: &Arc<ServerState>) -> Router {
    let database = cli_writer_store(state);
    let read_state = AccessGroupReadState {
        database: database.as_ref().map(|store| PostgresAccessGroupRead {
            store: Arc::clone(store),
        }),
        names: DisplayNames {
            store: PostgresDisplayNameStore {
                store: database,
                availability: Availability::default(),
            },
            // No shared agent registry exists yet, so no config agent's name resolves; B8610/B8612 add it and docs/deviations/B821.yaml records the gap
            registry: Arc::new(AgentRegistry::default()),
            // B9997 hands the registry's config servers in once the MCP registry lives in Shared
            config_servers: BTreeMap::new(),
        },
    };
    mount(Arc::new(read_state))
}

mod tests;
