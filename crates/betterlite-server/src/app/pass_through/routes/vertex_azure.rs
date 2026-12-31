mod azure_deps;
mod azure_router;
mod caller_keys;
mod live;
mod loader;
mod vertex_deps;

mod tests;

use std::sync::Arc;

use axum::Router;
use axum::extract::{MatchedPath, Request, State};
use axum::http::{StatusCode, header};
use axum::middleware::{Next, from_fn_with_state};
use axum::response::{IntoResponse as _, Response};
use axum::routing::any;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_server_passthrough::passthrough_vertex_live::LIVE_ENDPOINT;
use tower::ServiceExt as _;

use self::azure_deps::azure_router;
use self::live::live_router;
use self::vertex_deps::vertex_deps;
use super::deps::PassThroughState;
use crate::app::pass_through::IntakeDone;
use crate::app::pass_through::ports::vertex::RelayAdapter;
use crate::passthrough_saas_routes::body::request_body_bytes;
use crate::vertex_passthrough_routes::vertex_routes_router;

// LiteLLM includes the batch and file routers ahead of the pass-through router, so /{provider}/v1/... still reaches them under these prefixes
const PREFIXES: [&str; 5] = ["/vertex_ai", "/vertex-ai", "/azure", "/azure_ai", "/milvus"];
const COLLECTIONS: [&str; 2] = ["/v1/batches", "/v1/files"];
const METHODS: &[&str] = &["GET", "POST", "PUT", "DELETE", "PATCH"];

// Admission must use the matched template so other routes under the same prefix keep their own policy.
pub(crate) fn methods(path: &MatchedPath) -> Option<&'static [&'static str]> {
    let pattern = path.as_str();
    if matches!(pattern, LIVE_ENDPOINT | "/vertex_ai/discovery/{*endpoint}") {
        return Some(METHODS);
    }
    let prefix = pattern.strip_suffix("/{*endpoint}").or_else(|| {
        COLLECTIONS
            .into_iter()
            .find_map(|tail| pattern.strip_suffix(tail))
    })?;
    PREFIXES.contains(&prefix).then_some(METHODS)
}

// router already holds the /{provider}/v1 batch and file routes the catch-all routes would shadow
pub fn mount(router: Router, ps: &PassThroughState) -> Router {
    let relay = Arc::<RelayAdapter>::clone(&ps.ports.relay);
    let families = vertex_routes_router(vertex_deps(ps, relay)).merge(azure_router(ps));
    let mut mounted = families.clone().merge(live_router(ps, families.clone()));
    // a collection path gets a route without a capture, since a second match appends its captures and Path<String> refuses two
    for prefix in PREFIXES {
        for collection in COLLECTIONS {
            let path = format!("{prefix}{collection}");
            let target = families.clone();
            mounted = mounted.route(&path, any(move |request| rerouted(target, request)));
        }
    }
    let routes = mounted.route_layer(from_fn_with_state(router.clone(), family_front));
    router.merge(routes)
}

// FastAPI declares the five methods without HEAD, and axum's GET would answer it
async fn family_front(
    State(provider): State<Router>,
    mut request: Request,
    next: Next,
) -> Response {
    if !METHODS.contains(&request.method().as_str()) {
        return (
            StatusCode::METHOD_NOT_ALLOWED,
            [(header::ALLOW, METHODS.join(", "))],
        )
            .into_response();
    }
    if let Some(IntakeDone(done)) = request.extensions_mut().remove::<IntakeDone>() {
        // Public routes skip key auth, so their upload can still be in progress.
        if request.extensions().get::<UserAPIKeyAuth>().is_none()
            && let Err(response) = request_body_bytes(&mut request).await
        {
            return *response;
        }
        done.notify_one();
    }
    if provider_route(request.method().as_str(), request.uri().path()) {
        return rerouted(provider, request).await;
    }
    next.run(request).await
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
