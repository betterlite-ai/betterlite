use std::sync::Arc;

use axum::Router;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_server_management::bulk_user_routes;

use crate::app::spend::cli_writer_store;
use crate::state::ServerState;

mod audit;
mod backend;
mod budgets;
mod collaborators;
mod creation;
mod deletion;
mod error;
mod keys;
mod tests;

pub(super) struct Backend {
    server: Arc<ServerState>,
    store: Arc<PostgresStore>,
    organizations: Router,
    dependencies: backend::Dependencies,
}

pub(crate) fn routes(state: &Arc<ServerState>) -> Router {
    let backend = cli_writer_store(state).map(|store| Backend {
        server: Arc::clone(state),
        store,
        organizations: super::organization_members::routes(state),
        dependencies: backend::Dependencies::from_environment(&state.shared.environment),
    });
    bulk_user_routes::routes(backend)
}
