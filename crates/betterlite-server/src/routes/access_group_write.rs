use std::collections::BTreeMap;
use std::sync::Arc;

use axum::Router;
use betterlite_auth::agent_registry::AgentRegistry;
use betterlite_db::database_replica::availability::Availability;
use betterlite_server_management::access_group_read::names::{
    DisplayNames, PostgresDisplayNameStore,
};
use betterlite_server_management::access_group_write::database::PostgresAccessGroupWrite;
use betterlite_server_management::access_group_write::http::{
    AccessGroupWriteState, routes as mount,
};

use crate::app::spend::cli_writer_store;
use crate::state::ServerState;

mod effects;

use self::effects::GatewayEffects;

#[cfg_attr(test, mutants::skip)]
pub(crate) fn routes(state: &Arc<ServerState>) -> Router {
    let database = cli_writer_store(state);
    let write_state = AccessGroupWriteState {
        database: database.as_ref().map(|store| PostgresAccessGroupWrite {
            store: Arc::clone(store),
            effects: GatewayEffects,
        }),
        names: DisplayNames {
            store: PostgresDisplayNameStore {
                store: database,
                availability: Availability::default(),
            },
            // No shared agent registry exists yet, so no config agent's name resolves; B8610/B8612 add it and docs/deviations/B822.yaml records the gap
            registry: Arc::new(AgentRegistry::default()),
            // B9997 hands the registry's config servers in once the MCP registry lives in Shared
            config_servers: BTreeMap::new(),
        },
    };
    mount(Arc::new(write_state))
}
