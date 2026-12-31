use std::sync::Arc;

use axum::Router;
use axum::extract::{MatchedPath, Request, State};
use axum::http::Method;
use axum::middleware::{Next, from_fn_with_state};
use axum::response::Response;
use axum::routing::{MethodFilter, on};
use betterlite_server_passthrough::passthrough_openai_routes::helpers::is_websocket_upgrade;
use tower::ServiceExt as _;

const FIVE_METHODS: MethodFilter = MethodFilter::GET
    .or(MethodFilter::POST)
    .or(MethodFilter::PUT)
    .or(MethodFilter::DELETE)
    .or(MethodFilter::PATCH);
const READ_OR_WRITE: MethodFilter = MethodFilter::GET.or(MethodFilter::POST);
const READ_OR_DELETE: MethodFilter = MethodFilter::GET.or(MethodFilter::DELETE);
const GEMINI_OTHERS: MethodFilter = MethodFilter::PUT
    .or(MethodFilter::DELETE)
    .or(MethodFilter::PATCH);

// the keyed provider prefixes this task mounts; /openai_passthrough stays ahead of the files and batches routes, as in LiteLLM's include order
const PREFIXES: [&str; 8] = [
    "openai",
    "cohere",
    "mistral",
    "typesafe",
    "openrouter",
    "anthropic",
    "cursor",
    "nvidia_nim",
];

// Gemini's relay is public while the native routes authenticate, so the keyed side takes only the methods the native routes serve
const GEMINI_NATIVE: [(&str, MethodFilter); 4] = [
    ("/gemini/v1/files", READ_OR_WRITE),
    ("/gemini/v1/files/{*gemini_file}", READ_OR_DELETE),
    ("/gemini/v1/batches", READ_OR_WRITE),
    ("/gemini/v1/batches/{*gemini_batch}", READ_OR_WRITE),
];

pub struct NativeRoutes {
    pub native: Arc<Router>,
    pub relays: Arc<Router>,
}

// FastAPI's files and batches routers come before the provider pass-throughs, while axum's static provider prefixes shadow their /{provider} paths
pub fn with_native_routes(routes: NativeRoutes) -> Router {
    let shared = Arc::new(routes);
    // the native create, upload and list handlers read the provider as the one path parameter, so these two paths carry none of their own
    let mut tops = Router::new();
    for prefix in PREFIXES {
        tops = tops
            .route(
                &format!("/{prefix}/v1/files"),
                on(FIVE_METHODS, native_first),
            )
            .route(
                &format!("/{prefix}/v1/batches"),
                on(FIVE_METHODS, native_first),
            );
    }
    Router::clone(&shared.relays)
        .route_layer(from_fn_with_state(Arc::clone(&shared), native_tail))
        .merge(tops.with_state(shared))
}

pub fn gemini_native(native: Arc<Router>) -> Router {
    let mut router = Router::new();
    for (path, methods) in GEMINI_NATIVE {
        router = router.route(path, on(methods, forward));
    }
    router.with_state(native)
}

pub fn gemini_others(relay: Arc<Router>) -> Router {
    Router::new()
        .route("/gemini/v1/files", on(GEMINI_OTHERS, forward))
        .route("/gemini/v1/batches", on(GEMINI_OTHERS, forward))
        .with_state(relay)
}

async fn native_tail(
    State(routes): State<Arc<NativeRoutes>>,
    request: Request,
    next: Next,
) -> Response {
    if is_native(&request) {
        return forward(State(Arc::clone(&routes.native)), request).await;
    }
    next.run(request).await
}

async fn native_first(State(routes): State<Arc<NativeRoutes>>, request: Request) -> Response {
    let target = if is_native(&request) {
        &routes.native
    } else {
        &routes.relays
    };
    forward(State(Arc::clone(target)), request).await
}

// the target router matches the path again and sets the template the handlers and auth stages read
async fn forward(State(target): State<Arc<Router>>, mut request: Request) -> Response {
    request.extensions_mut().remove::<MatchedPath>();
    let Ok(response) = Router::clone(&target).oneshot(request).await;
    response
}

// the methods LiteLLM's /{provider}/v1/files and /{provider}/v1/batches routes take, a batch POST only on {batch_id}/cancel; an upgrade never matches an HTTP route
fn is_native(request: &Request) -> bool {
    let method = request.method();
    if *method == Method::GET && is_websocket_upgrade(request) {
        return false;
    }
    let path = request.uri().path().strip_prefix('/').unwrap_or_default();
    let Some((prefix, tail)) = path.split_once("/v1/") else {
        return false;
    };
    if !PREFIXES.contains(&prefix) {
        return false;
    }
    match tail.split_once('/') {
        None => {
            matches!(tail, "files" | "batches")
                && (*method == Method::GET || *method == Method::POST)
        }
        Some(("files", _)) => *method == Method::GET || *method == Method::DELETE,
        Some(("batches", batch)) => {
            *method == Method::GET || (*method == Method::POST && batch.ends_with("/cancel"))
        }
        Some(_) => false,
    }
}
