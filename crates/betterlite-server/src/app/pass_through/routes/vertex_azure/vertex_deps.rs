use std::collections::BTreeSet;
use std::sync::Arc;

use axum::Router;
use axum::extract::{Request, State};
use axum::http::uri::PathAndQuery;
use axum::http::{Error as HttpError, StatusCode, Uri};
use axum::response::{IntoResponse as _, Response};
use axum::routing::{MethodRouter, any};
use betterlite_auth::auth_headers::mode::flags;
use betterlite_models::json_provider_registry::JSONProviderRegistry;
use betterlite_models::model_registration::JsonObject;
use betterlite_models::provider_defaults_a::policies::ProviderPolicies;
use betterlite_models::provider_defaults_b::globals::GlobalCredentials;
use serde::Deserialize;
use tokio_util::task::TaskTracker;
use tower::ServiceExt as _;

use crate::app::pass_through::ports::router::PassthroughLookup;
use crate::app::pass_through::ports::vector::access::VectorAccessAdapter;
use crate::app::pass_through::ports::vertex::{CredentialAdapter, KeyAuthAdapter, RelayAdapter};
use crate::app::pass_through::routes::deps::PassThroughState;
use crate::endpoints::passthrough_config_reads::db_read::PASS_THROUGH_FIELD;
use crate::server::chat_setup::vertex_embedding::credential_parts;
use crate::state::ServerState;
use crate::vertex_passthrough_auth::router_model::VertexDeploymentLookup;
use crate::vertex_passthrough_routes::deps::{
    VertexAuthParts, VertexCredentialLookup, VertexKeyAuth, VertexRelay, VertexResolution,
    VertexRouteDeps, VertexStoreAccess,
};
use crate::vertex_passthrough_routes::vertex_routes_router;

// the two api_route prefixes; the discovery route sits under the first and the routes built per request tell them apart
const AI_PREFIX: &str = "/vertex_ai";
const AI_ALIAS_PREFIX: &str = "/vertex-ai";

// the one key of a pass_through_endpoints entry the caller-key filter reads
#[derive(Deserialize)]
struct EndpointHeaders {
    headers: Option<JsonObject>,
}

// B3623's routes over B8641's adapters, kept for the mount; each request adds its own auth parts
#[derive(Clone)]
pub(super) struct VertexHttp {
    server: Arc<ServerState>,
    key_auth: Arc<dyn VertexKeyAuth>,
    store_access: Arc<dyn VertexStoreAccess>,
    credentials: Arc<dyn VertexCredentialLookup>,
    deployment_lookup: Arc<dyn VertexDeploymentLookup>,
    relay: Arc<dyn VertexRelay>,
    resolution: VertexResolution,
    tasks: TaskTracker,
}

impl VertexHttp {
    pub(super) fn new(ps: &PassThroughState) -> Self {
        let ports = &ps.ports;
        Self {
            server: Arc::clone(&ps.routes.server),
            key_auth: Arc::<KeyAuthAdapter>::clone(&ports.key_auth),
            store_access: Arc::<VectorAccessAdapter>::clone(&ports.vector_access),
            credentials: Arc::<CredentialAdapter>::clone(&ports.credentials),
            deployment_lookup: Arc::<PassthroughLookup>::clone(&ports.deployment_lookup),
            relay: Arc::<RelayAdapter>::clone(&ports.relay),
            resolution: resolution(ps),
            tasks: ports.allowlists.tasks.clone(),
        }
    }

    // _prepare_vertex_auth_headers builds a VertexBase per call, so the executor and the SDK handles it keeps end with the request
    pub(super) fn request_deps(&self) -> VertexRouteDeps {
        let config = &self.server.config;
        let shared = &self.server.shared;
        let sections = &config.sections;
        let (clock, executor) = credential_parts(config, &shared.client, &shared.aws_credentials);
        VertexRouteDeps {
            key_auth: Arc::clone(&self.key_auth),
            store_access: Arc::clone(&self.store_access),
            credentials: Arc::clone(&self.credentials),
            deployment_lookup: Some(Arc::clone(&self.deployment_lookup)),
            relay: Arc::clone(&self.relay),
            resolution: self.resolution.clone(),
            auth: VertexAuthParts {
                clock,
                executor,
                tasks: self.tasks.clone(),
                master_key: config.general_settings.master_key.clone(),
                auth_mode: flags(&sections.auth_headers),
                custom_auth_configured: sections.custom_auth.callable.is_some(),
                litellm_key_header_name: sections.auth_headers.custom_key_header_name.clone(),
                endpoint_headers: endpoint_headers(&self.server),
            },
        }
    }
}

// get_llm_provider's inputs for the aiplatform route, read from the startup config like the rest of ps
fn resolution(ps: &PassThroughState) -> VertexResolution {
    let custom_handlers = &ps.config.sections.proxy_custom_dispatch.custom_provider_map;
    VertexResolution {
        model_cost: Arc::clone(&ps.model_cost),
        known_model_names: BTreeSet::new(),
        custom_providers: custom_handlers
            .iter()
            .map(|item| item.provider.clone())
            .collect(),
        environment: ps.environment.as_ref().clone(),
        registry: JSONProviderRegistry::load(),
        policies: ProviderPolicies::default(),
        globals: GlobalCredentials::from(ps.config.as_ref()),
    }
}

// _operator_configured_caller_key_header_names reads proxy_server.general_settings on each call, so an endpoint stored after mount counts
fn endpoint_headers(server: &ServerState) -> Vec<JsonObject> {
    let general = server.shared.config_sync.policy.general();
    let Some(listed) = general.get(PASS_THROUGH_FIELD) else {
        return Vec::new();
    };
    // serde's error quotes the stored value, which may hold a credential, so only a fixed text is logged
    let entries = Option::<Vec<EndpointHeaders>>::deserialize(listed).unwrap_or_else(|_invalid| {
        tracing::warn!("general_settings.pass_through_endpoints is not a list of endpoints, so it names no caller key header");
        None
    });
    drop(general);
    entries
        .into_iter()
        .flatten()
        .filter_map(|entry| entry.headers)
        .collect()
}

// one nest: the deps its requests build from and the prefix nest_service takes off their path
#[derive(Clone)]
struct Nested {
    http: VertexHttp,
    prefix: &'static str,
}

// nest_service took the prefix off, and the routes match the whole path, so it goes back on
fn restored_uri(uri: &Uri, prefix: &str) -> Result<Uri, HttpError> {
    let tail = uri.path_and_query().map_or("/", PathAndQuery::as_str);
    let mut parts = uri.clone().into_parts();
    parts.path_and_query = Some(PathAndQuery::try_from(format!("{prefix}{tail}"))?);
    Uri::from_parts(parts).map_err(HttpError::from)
}

// axum fixes a router's state at mount, so the routes are built again over this request's deps
async fn per_request(State(nested): State<Nested>, mut request: Request) -> Response {
    match restored_uri(request.uri(), nested.prefix) {
        Ok(uri) => *request.uri_mut() = uri,
        Err(error) => {
            tracing::error!(%error, "the Vertex pass-through path could not be rebuilt");
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    }
    vertex_routes_router(nested.http.request_deps())
        .oneshot(request)
        .await
        .unwrap_or_else(|never| match never {})
}

// a route capture would sit in the path parameters next to the one the routes built per request add, and nest_service keeps its own out
pub(super) fn vertex_router(ps: &PassThroughState) -> Router {
    let http = VertexHttp::new(ps);
    let underscore: MethodRouter = any(per_request).with_state(Nested {
        http: http.clone(),
        prefix: AI_PREFIX,
    });
    let alias: MethodRouter = any(per_request).with_state(Nested {
        http,
        prefix: AI_ALIAS_PREFIX,
    });
    Router::new()
        .nest_service(AI_PREFIX, underscore)
        .nest_service(AI_ALIAS_PREFIX, alias)
}
