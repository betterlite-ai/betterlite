use std::sync::Arc;

use axum::Router;
use axum::extract::{MatchedPath, RawPathParams, Request, State};
use axum::http::Method;
use axum::response::Response;
use axum::routing::{MethodFilter, on};
use tower::ServiceExt as _;

use super::sockets::{SocketRoutes, openai_endpoint};

const FIVE_METHODS: MethodFilter = MethodFilter::GET
    .or(MethodFilter::POST)
    .or(MethodFilter::PUT)
    .or(MethodFilter::DELETE)
    .or(MethodFilter::PATCH);

// each catch-all parameter keeps a name of its own, since the native router adds its provider, rest and batch_id parameters to these
const PATHS: [&str; 4] = [
    "/openai/v1/files",
    "/openai/v1/files/{*openai_file}",
    "/openai/v1/batches",
    "/openai/v1/batches/{*openai_batch}",
];

pub struct NativeRoutes {
    pub native: Router,
    pub sockets: Arc<SocketRoutes>,
}

// FastAPI's files and batches routers come before /openai/{endpoint:path}, while axum's static /openai prefix shadows their /{provider} paths
pub fn native_router(routes: Arc<NativeRoutes>) -> Router {
    let mut router = Router::new();
    for path in PATHS {
        router = router.route(path, on(FIVE_METHODS, native_first));
    }
    router.with_state(routes)
}

async fn native_first(
    State(routes): State<Arc<NativeRoutes>>,
    params: RawPathParams,
    mut request: Request,
) -> Response {
    if !is_native(request.method(), request.uri().path()) {
        let sockets = Arc::clone(&routes.sockets);
        return openai_endpoint(State(sockets), params, request).await;
    }
    // the native router matches the path again and sets the /{provider} template the auth stages read
    request.extensions_mut().remove::<MatchedPath>();
    let Ok(response) = routes.native.clone().oneshot(request).await;
    response
}

// the methods LiteLLM's /{provider}/v1/files and /{provider}/v1/batches routes take, a batch POST only on {batch_id}/cancel
fn is_native(method: &Method, path: &str) -> bool {
    let tail = path.strip_prefix("/openai/v1/").unwrap_or_default();
    match tail.split_once('/') {
        None => *method == Method::GET || *method == Method::POST,
        Some(("files", _)) => *method == Method::GET || *method == Method::DELETE,
        Some(("batches", batch)) => {
            *method == Method::GET || (*method == Method::POST && batch.ends_with("/cancel"))
        }
        Some(_) => false,
    }
}
