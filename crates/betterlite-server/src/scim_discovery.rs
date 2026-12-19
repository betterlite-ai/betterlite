mod catalog;
mod error;
mod handlers;
mod tests;

use self::error::DiscoveryError;
use crate::state::ServerState;
use axum::Router;
use axum::response::Response;
use axum::routing::get;
use std::sync::Arc;

pub(crate) fn routes(_state: &Arc<ServerState>) -> Router {
    Router::new()
        .route("/scim/v2", get(handlers::resource_types))
        .route("/scim/v2/", get(handlers::resource_types))
        .route("/scim/v2/ResourceTypes", get(handlers::resource_types))
        .route(
            "/scim/v2/ResourceTypes/{resource_type_id}",
            get(handlers::resource_type),
        )
        .route(
            "/scim/v2/Schemas",
            get(|| async {
                let data = catalog::load()?;
                Ok::<Response, DiscoveryError>(handlers::scim_json(handlers::ListBody {
                    schemas: [handlers::LIST_RESPONSE_SCHEMA],
                    total_results: data.schemas.len(),
                    resources: &data.schemas,
                }))
            }),
        )
        .route("/scim/v2/Schemas/{*schema_id}", get(handlers::schema))
        .route(
            "/scim/v2/ServiceProviderConfig",
            get(handlers::service_provider_config),
        )
}
