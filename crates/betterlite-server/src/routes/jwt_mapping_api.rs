use std::sync::Arc;

use axum::Router;
use betterlite_server_management::jwt_mapping_api::http::mount;
use betterlite_server_management::jwt_mapping_api::service::JwtMappingState;
use betterlite_server_management::jwt_mapping_api::store::JwtMappingStore;
use betterlite_server_management::jwt_mapping_api::store::postgres::PostgresJwtMappings;

use crate::app::spend::cli_writer_store;
use crate::state::ServerState;

pub(crate) fn routes(state: &Arc<ServerState>) -> Router {
    let store: Option<Arc<dyn JwtMappingStore>> = cli_writer_store(state)
        .map(|store| -> Arc<dyn JwtMappingStore> { Arc::new(PostgresJwtMappings { store }) });
    mount(JwtMappingState { store, cache: None })
}

mod tests;
