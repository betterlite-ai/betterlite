use std::sync::Arc;

use axum::Router;
use axum::extract::{MatchedPath, Request, State};
use axum::http::Method;
use axum::response::Response;
use axum::routing::{MethodFilter, MethodRouter, on};
use betterlite_server_passthrough::passthrough_openai_routes::helpers::is_websocket_upgrade;
use tower::ServiceExt as _;

const READ_OR_WRITE: MethodFilter = MethodFilter::GET.or(MethodFilter::POST);
const NOT_READ_OR_WRITE: MethodFilter = MethodFilter::PUT
    .or(MethodFilter::DELETE)
    .or(MethodFilter::PATCH);
const READ_OR_DELETE: MethodFilter = MethodFilter::GET.or(MethodFilter::DELETE);

// the keyed provider prefixes this task mounts; /openai_passthrough stays ahead of the files and batches routes, as in LiteLLM's include order
pub const PREFIXES: [&str; 8] = [
    "openai",
    "cohere",
    "mistral",
    "typesafe",
    "openrouter",
    "anthropic",
    "cursor",
    "nvidia_nim",
];

pub const GEMINI: [&str; 1] = ["gemini"];

pub struct NativeRoutes {
    pub native: Arc<Router>,
    pub openai: Arc<Router>,
}

// FastAPI's files and batches routers come before the provider pass-throughs, while axum's static provider prefixes shadow their /{provider} paths, so each path takes the methods the native routes serve here
pub fn native_methods(routes: NativeRoutes) -> Router {
    let native = Arc::clone(&routes.native);
    let openai = Arc::new(routes);
    let mut router = Router::new();
    for prefix in PREFIXES.into_iter().chain(GEMINI) {
        for (path, methods, _others) in native_paths(prefix) {
            let handler: MethodRouter = if prefix == "openai" {
                on(methods, native_first).with_state(Arc::clone(&openai))
            } else {
                on(methods, forward).with_state(Arc::clone(&native))
            };
            router = router.route(&path, handler);
        }
    }
    router
}

// the native routes lack these methods on the two paths without a parameter, so FastAPI falls through to the provider pass-through that owns the prefix
pub fn other_methods(prefixes: &[&str], relay: Arc<Router>) -> Router {
    let mut router = Router::new();
    for prefix in prefixes {
        for (path, _native, others) in native_paths(prefix) {
            if let Some(methods) = others {
                router = router.route(&path, on(methods, forward));
            }
        }
    }
    router.with_state(relay)
}

// the native create, upload and list handlers read the provider as the one path parameter, so the forwarded request matches the native router again; the provider relays read their endpoint as the one parameter, so a path with a parameter of its own never forwards to them
fn native_paths(prefix: &str) -> [(String, MethodFilter, Option<MethodFilter>); 4] {
    [
        (
            format!("/{prefix}/v1/files"),
            READ_OR_WRITE,
            Some(NOT_READ_OR_WRITE),
        ),
        (
            format!("/{prefix}/v1/files/{{*{prefix}_file}}"),
            READ_OR_DELETE,
            None,
        ),
        (
            format!("/{prefix}/v1/batches"),
            READ_OR_WRITE,
            Some(NOT_READ_OR_WRITE),
        ),
        (
            format!("/{prefix}/v1/batches/{{*{prefix}_batch}}"),
            READ_OR_WRITE,
            None,
        ),
    ]
}

async fn native_first(State(routes): State<Arc<NativeRoutes>>, request: Request) -> Response {
    let target = if is_native(&request) {
        &routes.native
    } else {
        &routes.openai
    };
    forward(State(Arc::clone(target)), request).await
}

// the target router matches the path again and sets the template the handlers and auth stages read
async fn forward(State(target): State<Arc<Router>>, mut request: Request) -> Response {
    request.extensions_mut().remove::<MatchedPath>();
    let Ok(response) = Router::clone(&target).oneshot(request).await;
    response
}

// only the native methods reach here; an upgrade never matches an HTTP route, and LiteLLM's batches router takes a POST on {batch_id} only as {batch_id}/cancel
fn is_native(request: &Request) -> bool {
    let method = request.method();
    if *method == Method::GET {
        return !is_websocket_upgrade(request);
    }
    *method != Method::POST
        || request
            .uri()
            .path()
            .split_once("/v1/batches/")
            .is_none_or(|(_prefix, batch)| batch.ends_with("/cancel"))
}
