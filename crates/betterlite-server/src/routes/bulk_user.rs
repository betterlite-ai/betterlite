use std::sync::Arc;

use axum::Router;
use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_server_management::bulk_user_routes;

use crate::state::ServerState;
use crate::state::shared::routed_stores;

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
    stores: RoutedStores,
    organizations: Router,
    dependencies: backend::Dependencies,
}

pub(crate) fn routes(state: &Arc<ServerState>) -> Router {
    let backend = routed_stores(state).map(|stores| Backend {
        server: Arc::clone(state),
        stores,
        organizations: super::organization_members::routes(state),
        dependencies: backend::Dependencies::from_environment(&state.shared.environment),
    });
    bulk_user_routes::routes(backend)
}
