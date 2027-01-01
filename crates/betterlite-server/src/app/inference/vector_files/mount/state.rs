use std::net::SocketAddr;
use std::sync::Arc;

use axum::Router;
use axum::extract::{ConnectInfo, OriginalUri, Request, State};
use axum::http::header::ALLOW;
use axum::http::request::Parts;
use axum::http::{Extensions, Method};
use axum::middleware::{Next, from_fn_with_state};
use axum::response::{IntoResponse as _, Response};
use betterlite_auth::auth_admission::principal::{PrincipalRequest, resolve_request_principal};
use betterlite_auth::auth_team_lookup::lookup::TeamLookup;
use betterlite_auth::auth_user_lookup::lookup::UserLookup;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_auth::route_match::templates::check_route_access;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::vector_store_registry::store::VectorStoreRegistry;
use tokio_util::task::TaskTracker;
use tower::ServiceExt as _;

use super::tables::ProviderEndpointTables;
use crate::api::file_content_route::catalog::ContentGrants;
use crate::api::vector_file_mutation_routes::state::VectorFileMutationRoutesState;
use crate::api::vector_file_routes::failure::detail_response;
use crate::api::vector_file_routes::processing::ProcessorSettings;
use crate::api::vector_file_routes::state::VectorFileRoutesState;
use crate::api::vector_search_routes::registry::{FileAccess, Stores};
use crate::api::vector_search_routes::search_id;
use crate::api::{vector_file_mutation_routes, vector_file_routes};
use crate::app::inference::router_calls::router_calls;
use crate::app::inference::vector_files::calls::catalog::{FileCatalog, with_resolution};
use crate::app::inference::vector_files::pipeline::VectorFileProcessor;
use crate::auth::auth_identity::AuthContext;
use crate::auth::route_match::decoded_route_path;
use crate::routes::with_request_timeout;
use crate::state::ServerState;
use crate::state::central_auth_checks::build::GatewayCache;

// The twelve attached-file routes over one state; the vector store routes' wildcard hands their paths to this router
pub(crate) fn file_router(
    server: &Arc<ServerState>,
    stores: &Stores,
    settings: ProcessorSettings,
) -> Option<Router> {
    let calls = router_calls(server)
        .inspect_err(|error| tracing::error!(%error, "vector store file routes not mounted"))
        .ok()?;
    let sections = &server.config.sections;
    let access = Arc::new(stores.file_access());
    let registry = VectorStoreRegistry {
        stores: stores.registry.stores.clone(),
        clock: Arc::clone(&stores.registry.clock),
        credentials: Arc::clone(&stores.registry.credentials),
    };
    let files = Arc::new(VectorFileRoutesState {
        catalog: FileCatalog::from_state(server).map(Arc::new),
        grants: Arc::new(ContentGrants::<'static, FileCatalog>::Configured {
            max_recurse_depth: server.auth_model_patterns.max_recurse_depth,
        }),
        managed_files: None,
        require_managed_files: sections.file_upload_options.require_managed_files,
        registry: Some(Arc::new(registry)),
        database: stores.database.is_some(),
        cache: Arc::<GatewayCache>::clone(&stores.cache),
        rows: Arc::<FileAccess>::clone(&access),
        permissions: access,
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
    let routes =
        vector_file_routes::routes(files).merge(vector_file_mutation_routes::routes(mutations));
    Some(with_request_timeout(routes))
}

// the six templates the twelve routes share: a create is the list path and an update or delete is the retrieve path
const FILE_PATHS: [&str; 6] = [
    vector_file_routes::LIST_PATH,
    vector_file_routes::V1_LIST_PATH,
    vector_file_routes::RETRIEVE_PATH,
    vector_file_routes::V1_RETRIEVE_PATH,
    vector_file_routes::CONTENT_PATH,
    vector_file_routes::V1_CONTENT_PATH,
];

// the decoded store id of an attached-file path
fn file_store_id(path: &str) -> Option<&str> {
    if !check_route_access(path, &FILE_PATHS) {
        return None;
    }
    let route = path.strip_prefix("/v1").unwrap_or(path);
    route.strip_prefix("/vector_stores/")?.split('/').next()
}

pub(crate) struct FileGate {
    pub(crate) server: Arc<ServerState>,
    pub(crate) files: Router,
}

// matchit refuses a {vector_store_id} route beside the vector store wildcard, so the wildcard's routes hand file paths to this router
pub(crate) fn with_files(app: Router, server: &Arc<ServerState>, files: Option<Router>) -> Router {
    let Some(files) = files else {
        return app;
    };
    let gate = Arc::new(FileGate {
        server: Arc::clone(server),
        files,
    });
    app.layer(from_fn_with_state(gate, route_files))
}

fn carry<Kept: Clone + Send + Sync + 'static>(from: &mut Extensions, to: &mut Extensions) {
    if let Some(value) = from.remove::<Kept>() {
        let _previous = to.insert(value);
    }
}

// a proxy without a master key admits its internal user as a key only, and the file handlers read the request's principal
fn with_caller(server: &ServerState, parts: &mut Parts) {
    if parts.extensions.get::<AuthContext>().is_some() {
        return;
    }
    let Some(key) = parts.extensions.get::<UserAPIKeyAuth>() else {
        return;
    };
    let peer = parts
        .extensions
        .get::<ConnectInfo<SocketAddr>>()
        .map(|ConnectInfo(address)| address.ip().to_string());
    let request = PrincipalRequest {
        peer: peer.as_deref(),
        scheme: "http",
        headers: &parts.headers,
        trusted_proxy_ranges: server
            .trusted_network
            .settings
            .trusted_proxy_ranges
            .as_ref(),
    };
    let principal = resolve_request_principal(&request, key);
    let _previous = parts.extensions.insert(AuthContext { principal });
}

// runs ahead of the wildcard's handler, so a file body reaches its handler without the wildcard's 2 MiB extractor limit
pub(crate) async fn route_files(
    State(gate): State<Arc<FileGate>>,
    request: Request,
    next: Next,
) -> Response {
    let Some(path) = decoded_route_path(request.uri().path()) else {
        return next.run(request).await;
    };
    let Some(store) = file_store_id(&path) else {
        return next.run(request).await;
    };
    // LiteLLM registers the path-valued search route first, so a POST ending in /search is a search
    if request.method() == Method::POST && search_id(&path).is_some() {
        return next.run(request).await;
    }
    // axum sends HEAD to the GET handlers and the index permissions would not see it as a read, where LiteLLM answers 405
    if request.method() == Method::HEAD {
        // LiteLLM's first route on the path answers the mismatch: the create on a list path, the read elsewhere
        let lists = [
            vector_file_routes::LIST_PATH,
            vector_file_routes::V1_LIST_PATH,
        ];
        let allow = if check_route_access(&path, &lists) {
            "POST"
        } else {
            "GET"
        };
        return ([(ALLOW, allow)], detail_response(405, "Method Not Allowed")).into_response();
    }
    // axum appends the wildcard's own `tail` to the path parameters, which breaks the file handlers' Path extractors, so the inner router starts from what the handlers and the pre-call step read
    let (mut parts, body) = request.into_parts();
    with_caller(&gate.server, &mut parts);
    let mut kept = Extensions::new();
    carry::<AuthContext>(&mut parts.extensions, &mut kept);
    carry::<UserAPIKeyAuth>(&mut parts.extensions, &mut kept);
    carry::<ConnectInfo<SocketAddr>>(&mut parts.extensions, &mut kept);
    carry::<OriginalUri>(&mut parts.extensions, &mut kept);
    carry::<TaskTracker>(&mut parts.extensions, &mut kept);
    parts.extensions = kept;
    let routed = gate.files.clone().oneshot(Request::from_parts(parts, body));
    let Ok(response) = with_resolution(&gate.server, store, routed).await;
    response
}
