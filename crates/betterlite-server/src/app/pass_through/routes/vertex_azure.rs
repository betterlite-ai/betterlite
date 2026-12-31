mod azure_deps;
mod azure_router;
mod vertex_deps;

mod tests;

use axum::extract::{MatchedPath, Request, State};
use axum::http::{Method, StatusCode};
use axum::middleware::{Next, from_fn_with_state};
use axum::response::{IntoResponse as _, Response};
use axum::routing::any;
use axum::{Json, Router};
use betterlite_error::envelope::DetailBody;
use betterlite_server_passthrough::passthrough_openai_routes::helpers::is_websocket_upgrade;
use tower::ServiceExt as _;

use self::azure_deps::azure_router;
use self::vertex_deps::vertex_router;
use super::deps::PassThroughState;

const LIVE_PATH: &str = "/vertex_ai/live";
const NO_LIVE_ROUTE: &str = "no Vertex Live route is installed";
// LiteLLM includes the batch and file routers ahead of the pass-through router, so /{provider}/v1/... still reaches them under these prefixes
const PREFIXES: [&str; 5] = ["/vertex_ai", "/vertex-ai", "/azure", "/azure_ai", "/milvus"];
const COLLECTIONS: [&str; 2] = ["/v1/batches", "/v1/files"];

#[derive(Clone)]
struct Front {
    families: Router,
    provider: Router,
}

// router already holds the /{provider}/v1 batch and file routes the catch-all routes would shadow
pub fn mount(router: Router, ps: &PassThroughState) -> Router {
    let provider = router.clone();
    let families = vertex_router(ps)
        .merge(azure_router(ps))
        .route_layer(from_fn_with_state(provider.clone(), family_front));
    let live = Router::new()
        .route(LIVE_PATH, any(vertex_live))
        .with_state(families.clone());
    // a collection path gets a route without a capture, since a second match appends its captures and Path<String> refuses two
    let mut collections = Router::<Front>::new();
    for prefix in PREFIXES {
        for collection in COLLECTIONS {
            let path = format!("{prefix}{collection}");
            collections = collections.route(&path, any(collection_front));
        }
    }
    let front = Front {
        families: families.clone(),
        provider,
    };
    router
        .merge(families)
        .merge(live)
        .merge(collections.with_state(front))
}

// FastAPI declares the five methods without HEAD, and axum's GET would answer it
async fn family_front(State(provider): State<Router>, request: Request, next: Next) -> Response {
    if request.method() == Method::HEAD {
        return StatusCode::METHOD_NOT_ALLOWED.into_response();
    }
    if provider_route(request.method().as_str(), request.uri().path()) {
        return rerouted(provider, request).await;
    }
    next.run(request).await
}

async fn collection_front(State(front): State<Front>, request: Request) -> Response {
    if provider_route(request.method().as_str(), request.uri().path()) {
        return rerouted(front.provider, request).await;
    }
    rerouted(front.families, request).await
}

// Starlette tries the next route on a method mismatch, so only these methods leave the pass-through catch-all
fn provider_route(method: &str, path: &str) -> bool {
    let Some(tail) = PREFIXES
        .into_iter()
        .find_map(|prefix| path.strip_prefix(prefix)?.strip_prefix("/v1/"))
    else {
        return false;
    };
    match (method, tail.split_once('/')) {
        ("GET" | "POST", None) => matches!(tail, "batches" | "files"),
        ("GET", Some(("batches" | "files", id))) | ("DELETE", Some(("files", id))) => {
            !id.is_empty()
        }
        ("POST", Some(("batches", id))) => id.ends_with("/cancel"),
        (_method, _shape) => false,
    }
}

// the inner router appends its template to a MatchedPath it finds, so the outer one goes first
async fn rerouted(target: Router, mut request: Request) -> Response {
    request.extensions_mut().remove::<MatchedPath>();
    target
        .oneshot(request)
        .await
        .unwrap_or_else(|never| match never {})
}

// FastAPI matches the app's websocket route only for an upgrade, so every HTTP request falls through to /vertex_ai/{endpoint:path}
async fn vertex_live(State(families): State<Router>, request: Request) -> Response {
    if request.method() == Method::GET && is_websocket_upgrade(&request) {
        let body = DetailBody {
            detail: NO_LIVE_ROUTE,
        };
        return (StatusCode::NOT_IMPLEMENTED, Json(body)).into_response();
    }
    rerouted(families, request).await
}
