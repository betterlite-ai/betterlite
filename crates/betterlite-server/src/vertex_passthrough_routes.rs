pub mod base;
pub mod core;
pub mod deps;
pub mod error;

mod tests;

use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::extract::{Extension, Path, Request, State};
use axum::response::Response;
use axum::routing::{MethodRouter, get};
use betterlite_core::api::vector_store_access::store::ManagedVectorStore;
use tracing::debug;

use self::base::VertexBaseKind;
use self::core::{VertexCoreCall, vertex_proxy_core};
use self::deps::VertexRouteDeps;
use self::error::VertexRouteError;
use crate::auth::auth_identity::AuthContext;

const DISCOVERY_ROUTE: &str = "/vertex_ai/discovery/{*endpoint}";
const AI_ROUTE: &str = "/vertex_ai/{*endpoint}";
const AI_ALIAS_ROUTE: &str = "/vertex-ai/{*endpoint}";

// the three api_route registrations; the hyphen path is the same handler, kept out of the schema
#[must_use]
pub fn vertex_routes_router(deps: VertexRouteDeps) -> Router {
    Router::new()
        .route(DISCOVERY_ROUTE, discovery_methods())
        .route(AI_ROUTE, aiplatform_methods())
        .route(AI_ALIAS_ROUTE, aiplatform_methods())
        .with_state(Arc::new(deps))
}

fn discovery_methods() -> MethodRouter<Arc<VertexRouteDeps>> {
    get(vertex_discovery_route)
        .post(vertex_discovery_route)
        .put(vertex_discovery_route)
        .delete(vertex_discovery_route)
        .patch(vertex_discovery_route)
}

fn aiplatform_methods() -> MethodRouter<Arc<VertexRouteDeps>> {
    get(vertex_aiplatform_route)
        .post(vertex_aiplatform_route)
        .put(vertex_aiplatform_route)
        .delete(vertex_aiplatform_route)
        .patch(vertex_aiplatform_route)
}

// vertex_discovery_proxy_route: no auth dependency, and the dataStores id names the store to check
async fn vertex_discovery_route(
    State(deps): State<Arc<VertexRouteDeps>>,
    Path(endpoint): Path<String>,
    mut request: Request,
) -> Response {
    match discovery_store(&deps, &endpoint).await {
        Ok(router_credentials) => {
            run_core(
                &deps,
                VertexBaseKind::Discovery,
                &endpoint,
                &mut request,
                router_credentials,
            )
            .await
        }
        Err(error) => error.into_response(),
    }
}

// vertex_proxy_route: the normal auth dependency ran first, and the state it left proves it
async fn vertex_aiplatform_route(
    State(deps): State<Arc<VertexRouteDeps>>,
    Extension(_caller): Extension<AuthContext>,
    Path(endpoint): Path<String>,
    mut request: Request,
) -> Response {
    run_core(
        &deps,
        VertexBaseKind::AiPlatform,
        &endpoint,
        &mut request,
        None,
    )
    .await
}

async fn run_core(
    deps: &VertexRouteDeps,
    kind: VertexBaseKind,
    endpoint: &str,
    request: &mut Request,
    router_credentials: Option<ManagedVectorStore>,
) -> Response {
    let call = VertexCoreCall {
        kind,
        endpoint,
        request,
        response: Response::new(Body::empty()),
        router_credentials,
    };
    match vertex_proxy_core(deps, call).await {
        Ok(response) => response,
        Err(error) => error.into_response(),
    }
}

async fn discovery_store(
    deps: &VertexRouteDeps,
    endpoint: &str,
) -> Result<Option<ManagedVectorStore>, VertexRouteError> {
    let Some(vector_store_id) = data_store_id(endpoint) else {
        return Ok(None);
    };
    debug!(vector_store_id, "Extracted vector store ID from endpoint");
    let store = deps.store_access.managed_store(vector_store_id).await?;
    match &store {
        Some(_) => debug!(vector_store_id, "Found vector store credentials for ID"),
        None => debug!(
            vector_store_id,
            "Vector store ID found in endpoint but no credentials found in registry"
        ),
    }
    Ok(store)
}

// re.search(r"dataStores/([^/]+)", endpoint): the first match anywhere, and only a slash ends the id
fn data_store_id(endpoint: &str) -> Option<&str> {
    let mut rest = endpoint;
    while let Some((_before, after)) = rest.split_once("dataStores/") {
        let id = after.split('/').next().unwrap_or_default();
        if !id.is_empty() {
            return Some(id);
        }
        rest = after;
    }
    None
}
