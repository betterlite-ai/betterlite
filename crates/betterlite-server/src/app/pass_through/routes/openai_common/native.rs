use std::sync::Arc;

use axum::Router;
use axum::extract::{MatchedPath, Request, State};
use axum::http::Method;
use axum::response::Response;
use axum::routing::{MethodFilter, MethodRouter, on};
use betterlite_auth::route_match::canonical::decoded_route_path;
use betterlite_server_passthrough::passthrough_openai_routes::helpers::is_websocket_upgrade;
use tower::ServiceExt as _;

const READ_OR_WRITE: MethodFilter = MethodFilter::GET.or(MethodFilter::POST);
const NOT_READ_OR_WRITE: MethodFilter = MethodFilter::PUT
    .or(MethodFilter::DELETE)
    .or(MethodFilter::PATCH);
const READ_OR_DELETE: MethodFilter = MethodFilter::GET.or(MethodFilter::DELETE);
const NOT_READ_OR_DELETE: MethodFilter = MethodFilter::POST
    .or(MethodFilter::PUT)
    .or(MethodFilter::PATCH);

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

// the /openai and /nvidia_nim pass-through routes that read their endpoint from the path, so a request already matched on a path with a parameter of its own can reach them
pub struct Fallthroughs {
    pub openai: Arc<Router>,
    pub nvidia: Arc<Router>,
}

struct Fallthrough {
    native: Arc<Router>,
    relay: Arc<Router>,
    upgrades: bool,
}

// FastAPI's files and batches routers come before the provider pass-throughs, while axum's static provider prefixes shadow their /{provider} paths, so each path takes the methods the native routes serve here
pub fn native_methods(native: &Arc<Router>, fallthroughs: &Fallthroughs) -> Router {
    let mut router = Router::new();
    for prefix in PREFIXES.into_iter().chain(GEMINI) {
        let dispatch = fallthrough(fallthroughs, prefix).map(|relay| {
            Arc::new(Fallthrough {
                native: Arc::clone(native),
                relay: Arc::clone(relay),
                upgrades: prefix == "openai",
            })
        });
        for (path, methods, _others) in native_paths(prefix) {
            let handler: MethodRouter = match &dispatch {
                Some(routes) => on(methods, native_first).with_state(Arc::clone(routes)),
                None => on(methods, forward).with_state(Arc::clone(native)),
            };
            router = router.route(&path, handler);
        }
    }
    router
}

// the native routes lack these methods, so FastAPI falls through to the provider pass-through that owns the prefix; the provider relays read their endpoint as the one path parameter, so only a fall-through route takes the paths with a parameter of their own
pub fn other_methods(relays: &Arc<Router>, fallthroughs: &Fallthroughs) -> Router {
    let mut router = Router::new();
    for prefix in PREFIXES {
        let [files, file, batches, batch] = native_paths(prefix);
        for (path, _native, others) in [files, batches] {
            router = router.route(&path, on(others, forward).with_state(Arc::clone(relays)));
        }
        if let Some(relay) = fallthrough(fallthroughs, prefix) {
            for (path, _native, others) in [file, batch] {
                router = router.route(&path, on(others, forward).with_state(Arc::clone(relay)));
            }
        }
    }
    router
}

pub fn gemini_others(relay: Arc<Router>) -> Router {
    let [files, _file, batches, _batch] = native_paths("gemini");
    Router::new()
        .route(&files.0, on(files.2, forward))
        .route(&batches.0, on(batches.2, forward))
        .with_state(relay)
}

fn fallthrough<'routes>(
    fallthroughs: &'routes Fallthroughs,
    prefix: &str,
) -> Option<&'routes Arc<Router>> {
    match prefix {
        "openai" => Some(&fallthroughs.openai),
        "nvidia_nim" => Some(&fallthroughs.nvidia),
        _ => None,
    }
}

// the native create, upload and list handlers read the provider as the one path parameter, so the forwarded request matches the native router again
fn native_paths(prefix: &str) -> [(String, MethodFilter, MethodFilter); 4] {
    [
        (
            format!("/{prefix}/v1/files"),
            READ_OR_WRITE,
            NOT_READ_OR_WRITE,
        ),
        (
            format!("/{prefix}/v1/files/{{*{prefix}_file}}"),
            READ_OR_DELETE,
            NOT_READ_OR_DELETE,
        ),
        (
            format!("/{prefix}/v1/batches"),
            READ_OR_WRITE,
            NOT_READ_OR_WRITE,
        ),
        (
            format!("/{prefix}/v1/batches/{{*{prefix}_batch}}"),
            READ_OR_WRITE,
            NOT_READ_OR_WRITE,
        ),
    ]
}

async fn native_first(State(routes): State<Arc<Fallthrough>>, request: Request) -> Response {
    let target = if is_native(&request, routes.upgrades) {
        &routes.native
    } else {
        &routes.relay
    };
    forward(State(Arc::clone(target)), request).await
}

// the target router matches the path again and sets the template the handlers and auth stages read
async fn forward(State(target): State<Arc<Router>>, mut request: Request) -> Response {
    request.extensions_mut().remove::<MatchedPath>();
    let Ok(response) = Router::clone(&target).oneshot(request).await;
    response
}

// only the native methods reach here; an upgrade never matches an HTTP route, and LiteLLM's batches router takes a POST on {batch_id} only as {batch_id}/cancel of the decoded path
fn is_native(request: &Request, upgrades: bool) -> bool {
    let method = request.method();
    if *method == Method::GET {
        return !(upgrades && is_websocket_upgrade(request));
    }
    if *method != Method::POST {
        return true;
    }
    let Some(route) = decoded_route_path(request.uri().path()) else {
        return true;
    };
    route
        .split_once("/v1/batches/")
        .is_none_or(|(_prefix, batch)| batch.ends_with("/cancel"))
}
