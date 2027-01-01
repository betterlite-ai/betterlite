use std::sync::Arc;

use axum::Router;
use betterlite_auth::auth_team_lookup::lookup::TeamLookup;
use betterlite_auth::auth_user_lookup::lookup::UserLookup;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::vector_store_registry::store::VectorStoreRegistry;

use super::tables::ProviderEndpointTables;
use crate::api::file_content_route::catalog::{ConfigCatalog, ContentGrants};
use crate::api::vector_file_mutation_routes::state::VectorFileMutationRoutesState;
use crate::api::vector_file_routes::processing::ProcessorSettings;
use crate::api::vector_file_routes::state::VectorFileRoutesState;
use crate::api::vector_search_routes::registry::Stores;
use crate::api::{vector_file_mutation_routes, vector_file_routes};
use crate::app::inference::router_calls::router_calls;
use crate::app::inference::vector_files::pipeline::VectorFileProcessor;
use crate::state::ServerState;
use crate::state::central_auth_checks::build::GatewayCache;

// The twelve attached-file routes over one state; the vector store routes' wildcard hands their paths to this router
pub(crate) fn file_router(
    server: &Arc<ServerState>,
    stores: &Arc<Stores>,
    settings: ProcessorSettings,
) -> Option<Router> {
    let calls = router_calls(server)
        .inspect_err(|error| tracing::error!(%error, "vector store file routes not mounted"))
        .ok()?;
    let sections = &server.config.sections;
    let registry = VectorStoreRegistry {
        stores: stores.registry.stores.clone(),
        clock: Arc::clone(&stores.registry.clock),
        credentials: Arc::clone(&stores.registry.credentials),
    };
    let files = Arc::new(VectorFileRoutesState {
        catalog: server
            .shared
            .router
            .get()
            .map(|router| Arc::new(ConfigCatalog { router })),
        grants: Arc::new(ContentGrants::<'static, ConfigCatalog>::Configured {
            max_recurse_depth: server.auth_model_patterns.max_recurse_depth,
        }),
        managed_files: None,
        require_managed_files: sections.file_upload_options.require_managed_files,
        registry: Some(Arc::new(registry)),
        database: stores.database.is_some(),
        cache: Arc::<GatewayCache>::clone(&stores.cache),
        rows: Arc::<Stores>::clone(stores),
        permissions: Arc::<Stores>::clone(stores),
        teams: Arc::<TeamLookup>::clone(&stores.teams),
        session_teams: Arc::<UserLookup>::clone(&stores.users),
        tables: Arc::new(ProviderEndpointTables),
        processing: Arc::new(VectorFileProcessor::new(server, &calls)),
        settings,
    });
    let mutations = Arc::new(VectorFileMutationRoutesState {
        files: Arc::clone(&files),
        request_body: sections.request_body,
        limits: ApiLimits::default(),
    });
    Some(vector_file_routes::routes(files).merge(vector_file_mutation_routes::routes(mutations)))
}

// the twelve attached-file paths: /{store}/files, /{store}/files/{file} and /{store}/files/{file}/content
pub(crate) fn is_file_path(path: &str) -> bool {
    let Some(rest) = path
        .strip_prefix("/v1/vector_stores/")
        .or_else(|| path.strip_prefix("/vector_stores/"))
    else {
        return false;
    };
    let tail: Vec<&str> = rest.split('/').skip(1).collect();
    match tail.as_slice() {
        ["files"] => true,
        ["files", file] | ["files", file, "content"] => !file.is_empty(),
        _ => false,
    }
}
