pub mod generation;
mod keys;
mod people;
mod ports;
mod teams;
mod tests;

use std::sync::Arc;

use axum::Router;
use betterlite_config::loader::ConfigError;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_server_management::sso::{self, Services};
use betterlite_server_management::team_logging_controls::access::team_access;
use betterlite_server_ops::memory_routes::postgres::PostgresMemory;
use betterlite_server_ops::memory_routes::state::{MemoryDatabase, MemoryRouteState};
use betterlite_server_ops::memory_routes::{MEMORY_PATH, memory_routes};

use self::ports::sso_ports;
use crate::state::ServerState;

// the memory paths in LiteLLM's route syntax, for the route gate and the dependency-style 401
pub(crate) const MEMORY_ROUTES: [&str; 2] = [MEMORY_PATH, "/v1/memory/{key:path}"];

// the keyed SSO status routes the route gate admits; LiteLLM checks no key on the debug pair, so the gate leaves it out
pub(crate) const SSO_ROUTES: [&str; 2] = ["/sso/get/ui_settings", "/sso/readiness"];

// B8541's memory router, merged as is since the key path keeps its slashes, and B063's keyed SSO router
#[cfg_attr(test, mutants::skip)]
pub fn mount(router: Router, state: &Arc<ServerState>) -> Router {
    let database = state.shared.db.as_ref().map(|store| {
        let rows = Arc::new(PostgresMemory {
            store: PostgresStore::clone(store),
        });
        MemoryDatabase {
            rows: Arc::<PostgresMemory>::clone(&rows),
            teams: rows,
            access: team_access(state.auth_key_validation.user_lookup(state, None)),
        }
    });
    let memory = router.merge(memory_routes(MemoryRouteState { database }));
    match sso_router(state, sso::routes) {
        Some(keyed) => memory.merge(keyed),
        None => memory,
    }
}

// LiteLLM checks no key on the login entry, callbacks, SAML and CLI routes, so they sit outside the auth layers
pub fn mount_public(router: Router, state: &Arc<ServerState>) -> Router {
    match sso_router(state, sso::public_routes) {
        Some(public) => router.merge(public),
        None => router,
    }
}

// Each mount builds its own services over the one settings sender; the keyed and public routers share no cache.
fn sso_router(
    state: &Arc<ServerState>,
    compose: fn(&Services) -> Result<Router, ConfigError>,
) -> Option<Router> {
    let Some(loaded) = state.shared.sso.get() else {
        tracing::error!("the SSO settings were not loaded before the routes mounted");
        return None;
    };
    let ports = sso_ports(state)
        .inspect_err(|error| tracing::error!(%error, "the SSO services cannot be built"))
        .ok()?;
    compose(&ports.services(loaded.settings.subscribe()))
        .inspect_err(|error| tracing::error!(%error, "the SSO configuration is invalid"))
        .ok()
}
