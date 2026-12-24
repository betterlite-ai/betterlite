pub mod generation;
mod keys;
mod people;
mod ports;
mod teams;
mod tests;

use std::sync::Arc;

use axum::Router;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_server_management::team_logging_controls::access::team_access;
use betterlite_server_ops::memory_routes::postgres::PostgresMemory;
use betterlite_server_ops::memory_routes::state::{MemoryDatabase, MemoryRouteState};
use betterlite_server_ops::memory_routes::{MEMORY_PATH, memory_routes};

use crate::state::ServerState;

// the memory paths in LiteLLM's route syntax, for the route gate and the dependency-style 401
pub(crate) const MEMORY_ROUTES: [&str; 2] = [MEMORY_PATH, "/v1/memory/{key:path}"];

// the keyed SSO status routes the gate admits; the debug pair stays out and answers 404, since admitted here it would want a key LiteLLM never asks for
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
    let Some(loaded) = state.shared.sso.get() else {
        tracing::error!("the SSO routers were not built before the routes mounted");
        return memory;
    };
    memory.merge(loaded.keyed.clone())
}

// LiteLLM checks no key on the login entry, callbacks, SAML and CLI routes, so they sit outside the auth layers
pub fn mount_public(router: Router, state: &Arc<ServerState>) -> Router {
    let Some(loaded) = state.shared.sso.get() else {
        return router;
    };
    router.merge(loaded.public.clone())
}
