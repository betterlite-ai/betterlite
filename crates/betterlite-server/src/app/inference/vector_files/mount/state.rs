use std::mem::take;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::extract::{ConnectInfo, OriginalUri, Request, State};
use axum::http::request::Parts;
use axum::http::{Extensions, Method};
use axum::middleware::{Next, from_fn, from_fn_with_state};
use axum::response::Response;
use betterlite_auth::auth_admission::principal::{PrincipalRequest, resolve_request_principal};
use betterlite_auth::auth_route_patterns::public_routes::check_configured_public_routes;
use betterlite_auth::auth_team_lookup::lookup::TeamLookup;
use betterlite_auth::auth_user_lookup::lookup::UserLookup;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_auth::route_match::templates::check_route_access;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::vector_store_registry::store::VectorStoreRegistry;
use tokio::time::timeout;
use tower::ServiceExt as _;

use super::tables::ProviderEndpointTables;
use crate::api::file_content_route::catalog::ContentGrants;
use crate::api::vector_file_mutation_routes::state::VectorFileMutationRoutesState;
use crate::api::vector_file_routes::processing::ProcessorSettings;
use crate::api::vector_file_routes::state::VectorFileRoutesState;
use crate::api::vector_search_routes::registry::{FileAccess, Stores};
use crate::api::vector_search_routes::{search_id, timeout_response};
use crate::api::vector_store_routes::vector_method_error;
use crate::api::{vector_file_mutation_routes, vector_file_routes};
use crate::app::inference::router_calls::router_calls;
use crate::app::inference::vector_files::calls::catalog::{FileCatalog, with_resolution};
use crate::app::inference::vector_files::pipeline::VectorFileProcessor;
use crate::auth::auth_identity::AuthContext;
use crate::auth::failures::stage_failure_response;
use crate::auth::route_match::decoded_route_path;
use crate::routes::with_request_timeout;
use crate::state::ServerState;
use crate::state::central_auth_checks::build::GatewayCache;
use crate::virtual_key_auth::authorize;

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

// the six templates the twelve routes share, the methods their routes take and the Allow of the first route LiteLLM mounts on each
pub(crate) const FILE_PATHS: [(&str, &[&str], &str); 6] = [
    (vector_file_routes::LIST_PATH, &["GET", "POST"], "POST"),
    (vector_file_routes::V1_LIST_PATH, &["GET", "POST"], "POST"),
    (
        vector_file_routes::RETRIEVE_PATH,
        &["GET", "POST", "DELETE"],
        "GET",
    ),
    (
        vector_file_routes::V1_RETRIEVE_PATH,
        &["GET", "POST", "DELETE"],
        "GET",
    ),
    (vector_file_routes::CONTENT_PATH, &["GET"], "GET"),
    (vector_file_routes::V1_CONTENT_PATH, &["GET"], "GET"),
];

// the decoded store id of an attached-file path
fn file_store_id(path: &str) -> Option<&str> {
    if !FILE_PATHS
        .iter()
        .any(|(template, ..)| check_route_access(path, &[*template]))
    {
        return None;
    }
    let route = path.strip_prefix("/v1").unwrap_or(path);
    route.strip_prefix("/vector_stores/")?.split('/').next()
}

// the wildcard has no outer auth deadline, so a public route reading its body in authorize gets the inner router's 30 s
const AUTH_DEADLINE: Duration = Duration::from_secs(30);

pub(crate) struct FileGate {
    server: Arc<ServerState>,
    files: Router,
}

impl FileGate {
    pub(crate) fn new(server: &Arc<ServerState>, files: Router) -> Arc<Self> {
        Arc::new(Self {
            server: Arc::clone(server),
            files: files.route_layer(from_fn(restore)),
        })
    }
}

// matchit refuses a {vector_store_id} route beside the vector store wildcard, so the wildcard's routes hand file paths to this router
pub(crate) fn with_files(app: Router, server: &Arc<ServerState>, files: Option<Router>) -> Router {
    let Some(routes) = files else {
        return app;
    };
    app.layer(from_fn_with_state(
        FileGate::new(server, routes),
        route_files,
    ))
}

// the outer request's extensions, which the inner router's handlers get back under its own route match
#[derive(Clone)]
struct Outer(Extensions);

async fn restore(mut request: Request, next: Next) -> Response {
    if let Some(Outer(mut outer)) = request.extensions_mut().remove::<Outer>() {
        outer.extend(take(request.extensions_mut()));
        *request.extensions_mut() = outer;
    }
    next.run(request).await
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
    // route_match::stage answers a wrong method first in production; axum would send HEAD to the GET handlers
    if let Some(response) = vector_method_error(&path, request.method()) {
        return response;
    }
    // LiteLLM registers the path-valued search route first, so a POST ending in /search is a search
    if request.method() == Method::POST && search_id(&path).is_some() {
        return next.run(request).await;
    }
    // the key auth stage skips a configured public route, and LiteLLM's auth builder answers it with an INTERNAL_USER_VIEW_ONLY caller
    let anonymous = request.extensions().get::<AuthContext>().is_none()
        && request.extensions().get::<UserAPIKeyAuth>().is_none();
    let public_routes = &gate
        .server
        .config
        .sections
        .auth_route_patterns
        .public_routes;
    let admitted = if anonymous && check_configured_public_routes(&path, Ok(public_routes)) {
        let master = gate.server.config.general_settings.master_key.clone();
        let server = Arc::clone(&gate.server);
        let authorizing = Box::pin(authorize(server, master, request, stage_failure_response));
        match timeout(AUTH_DEADLINE, authorizing).await {
            Ok(Ok(authorized)) => authorized,
            Ok(Err(denied)) => return *denied.response,
            Err(_elapsed) => return timeout_response(),
        }
    } else {
        request
    };
    forward_files(&gate, store, admitted).await
}

async fn forward_files(gate: &FileGate, store: &str, admitted: Request) -> Response {
    // axum appends every match to the path parameters, so the inner router matches from an empty map and restore puts the outer extensions back under its own
    let (mut parts, body) = admitted.into_parts();
    with_caller(&gate.server, &mut parts);
    let mut outer = take(&mut parts.extensions);
    if let Some(original) = outer.remove::<OriginalUri>() {
        let _routed_uri = parts.extensions.insert(original);
    }
    let _stashed = parts.extensions.insert(Outer(outer));
    let routed = gate.files.clone().oneshot(Request::from_parts(parts, body));
    let Ok(response) = with_resolution(&gate.server, store, routed).await;
    response
}
