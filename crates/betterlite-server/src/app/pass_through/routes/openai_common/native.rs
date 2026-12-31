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

const ROUTE_METHODS: [&str; 5] = ["GET", "POST", "PUT", "DELETE", "PATCH"];
const FILE_METHODS: [&str; 2] = ["GET", "DELETE"];
const BATCH_METHODS: [&str; 2] = ["GET", "POST"];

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

// the key auth stack a router of the native files and batches paths sits in: the application's, with the native routes, or a public one, with the provider relays
#[derive(Clone, Copy)]
pub enum Side<'routes> {
    Native(&'routes Arc<Router>),
    Relay(&'routes Arc<Router>),
}

struct NativePath {
    path: String,
    item: bool,
    served: MethodFilter,
    unserved: MethodFilter,
    // every method the path answers across both key auth stacks
    allowed: &'static [&'static str],
}

// FastAPI refuses a method no route on the path takes before any dependency runs, and the key auth stage reads the body, so route_match checks these templates and starts the intake deadline ahead of the application's key auth
pub(crate) fn intake_methods(path: &MatchedPath) -> Option<&'static [&'static str]> {
    let template = path.as_str();
    let (prefix, _rest) = template.strip_prefix('/')?.split_once('/')?;
    if !PREFIXES
        .into_iter()
        .chain(GEMINI)
        .any(|known| known == prefix)
    {
        return None;
    }
    native_paths(prefix)
        .into_iter()
        .find(|native| native.path == template)
        .map(|native| native.allowed)
}

// FastAPI's files and batches routers come before the provider pass-throughs, while axum's static provider prefixes shadow their /{provider} paths, so the native side takes the methods the native routes serve; for the rest FastAPI falls through to the pass-through that owns the prefix, and since the provider relays read their endpoint as the one path parameter, only a fall-through route takes the paths with a parameter of their own
pub fn provider_paths<Prefixes>(
    side: Side<'_>,
    prefixes: Prefixes,
    fallthroughs: &Fallthroughs,
) -> Router
where
    Prefixes: IntoIterator<Item = &'static str>,
{
    let mut router = Router::new();
    for prefix in prefixes {
        let relay = fallthrough(fallthroughs, prefix);
        for NativePath {
            path,
            item,
            served,
            unserved,
            ..
        } in native_paths(prefix)
        {
            let handler: MethodRouter = match side {
                Side::Native(native) => match relay {
                    Some(owner) => on(served, native_first).with_state(Arc::new(Fallthrough {
                        native: Arc::clone(native),
                        relay: Arc::clone(owner),
                        upgrades: prefix == "openai",
                    })),
                    None => on(served, forward).with_state(Arc::clone(native)),
                },
                Side::Relay(relays) => {
                    let target = if item { relay } else { Some(relays) };
                    let Some(owner) = target else {
                        continue;
                    };
                    on(unserved, forward).with_state(Arc::clone(owner))
                }
            };
            router = router.route(&path, handler);
        }
    }
    router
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
fn native_paths(prefix: &str) -> [NativePath; 4] {
    let relayed = matches!(prefix, "openai" | "nvidia_nim");
    [
        NativePath {
            path: format!("/{prefix}/v1/files"),
            item: false,
            served: READ_OR_WRITE,
            unserved: NOT_READ_OR_WRITE,
            allowed: &ROUTE_METHODS,
        },
        NativePath {
            path: format!("/{prefix}/v1/files/{{*{prefix}_file}}"),
            item: true,
            served: READ_OR_DELETE,
            unserved: NOT_READ_OR_DELETE,
            allowed: if relayed {
                &ROUTE_METHODS
            } else {
                &FILE_METHODS
            },
        },
        NativePath {
            path: format!("/{prefix}/v1/batches"),
            item: false,
            served: READ_OR_WRITE,
            unserved: NOT_READ_OR_WRITE,
            allowed: &ROUTE_METHODS,
        },
        NativePath {
            path: format!("/{prefix}/v1/batches/{{*{prefix}_batch}}"),
            item: true,
            served: READ_OR_WRITE,
            unserved: NOT_READ_OR_WRITE,
            allowed: if relayed {
                &ROUTE_METHODS
            } else {
                &BATCH_METHODS
            },
        },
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
