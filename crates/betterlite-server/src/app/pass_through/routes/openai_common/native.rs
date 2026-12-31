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

pub(super) const ROUTE_METHODS: [&str; 5] = ["GET", "POST", "PUT", "DELETE", "PATCH"];
const FILE_METHODS: [&str; 2] = ["GET", "DELETE"];
const BATCH_METHODS: [&str; 2] = ["GET", "POST"];

// the application's own files and batches routes, which a provider prefix written encoded reaches since axum matches the raw path
const APPLICATION_PATHS: [&str; 2] = ["/{provider}/v1/files", "/{provider}/v1/batches"];
const RESOURCES: [&str; 2] = ["v1/files", "v1/batches"];

#[derive(Clone, Copy)]
pub enum Provider {
    OpenAi,
    Cohere,
    Mistral,
    Typesafe,
    OpenRouter,
    Anthropic,
    Cursor,
    NvidiaNim,
    Gemini,
}

// the pass-through that takes what the native routes refuse on a path with a parameter of its own, since it reads its endpoint from the path
#[derive(Clone, Copy)]
enum Owner {
    OpenAi,
    Nvidia,
}

impl Provider {
    const fn prefix(self) -> &'static str {
        match self {
            Self::OpenAi => "openai",
            Self::Cohere => "cohere",
            Self::Mistral => "mistral",
            Self::Typesafe => "typesafe",
            Self::OpenRouter => "openrouter",
            Self::Anthropic => "anthropic",
            Self::Cursor => "cursor",
            Self::NvidiaNim => "nvidia_nim",
            Self::Gemini => "gemini",
        }
    }

    // the other provider relays read their endpoint as the one path parameter, so they own no path with a parameter of its own
    const fn owner(self) -> Option<Owner> {
        match self {
            Self::OpenAi => Some(Owner::OpenAi),
            Self::NvidiaNim => Some(Owner::Nvidia),
            Self::Cohere
            | Self::Mistral
            | Self::Typesafe
            | Self::OpenRouter
            | Self::Anthropic
            | Self::Cursor
            | Self::Gemini => None,
        }
    }
}

// the keyed providers this task mounts; /openai_passthrough stays ahead of the files and batches routes, as in LiteLLM's include order
pub const KEYED: [Provider; 8] = [
    Provider::OpenAi,
    Provider::Cohere,
    Provider::Mistral,
    Provider::Typesafe,
    Provider::OpenRouter,
    Provider::Anthropic,
    Provider::Cursor,
    Provider::NvidiaNim,
];

pub const GEMINI: [Provider; 1] = [Provider::Gemini];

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
    native_paths(mounted(template)?)
        .into_iter()
        .find(|native| native.path == template)
        .map(|native| native.allowed)
}

// Starlette matches the decoded path, so a provider prefix written encoded is the same provider's native route, which here no route of this family fronts to end the intake deadline
pub(crate) fn is_encoded_prefix(template: &str, route: &str) -> bool {
    APPLICATION_PATHS
        .iter()
        .any(|path| template.starts_with(path))
        && mounted(route).is_some()
}

// a decoded path that names a mounted provider's files or batches list or one item of it
pub(super) fn is_native_route(route: &str) -> bool {
    let Some((_prefix, rest)) = route
        .strip_prefix('/')
        .and_then(|path| path.split_once('/'))
    else {
        return false;
    };
    mounted(route).is_some()
        && RESOURCES.iter().any(|resource| {
            rest == *resource
                || rest
                    .strip_prefix(resource)
                    .and_then(|tail| tail.strip_prefix('/'))
                    .is_some_and(|item| !item.is_empty())
        })
}

// the mounted provider whose prefix a path or template starts with
fn mounted(path: &str) -> Option<Provider> {
    let (prefix, _rest) = path.strip_prefix('/')?.split_once('/')?;
    KEYED
        .into_iter()
        .chain(GEMINI)
        .find(|provider| provider.prefix() == prefix)
}

// FastAPI's files and batches routers come before the provider pass-throughs, while axum's static provider prefixes shadow their /{provider} paths, so the native side takes the methods the native routes serve; for the rest FastAPI falls through to the pass-through that owns the prefix, and since the provider relays read their endpoint as the one path parameter, only a fall-through route takes the paths with a parameter of their own
pub fn provider_paths<Providers>(
    side: Side<'_>,
    providers: Providers,
    fallthroughs: &Fallthroughs,
) -> Router
where
    Providers: IntoIterator<Item = Provider>,
{
    let mut router = Router::new();
    for provider in providers {
        // only the OpenAI pass-through serves a WebSocket
        let owner = provider.owner().map(|owned| match owned {
            Owner::OpenAi => (&fallthroughs.openai, true),
            Owner::Nvidia => (&fallthroughs.nvidia, false),
        });
        for NativePath {
            path,
            item,
            served,
            unserved,
            ..
        } in native_paths(provider)
        {
            let handler: MethodRouter = match side {
                Side::Native(native) => match owner {
                    Some((relay, upgrades)) => {
                        on(served, native_first).with_state(Arc::new(Fallthrough {
                            native: Arc::clone(native),
                            relay: Arc::clone(relay),
                            upgrades,
                        }))
                    }
                    None => on(served, forward).with_state(Arc::clone(native)),
                },
                Side::Relay(relays) => {
                    let target = if item {
                        owner.map(|(relay, _upgrades)| relay)
                    } else {
                        Some(relays)
                    };
                    let Some(relay) = target else {
                        continue;
                    };
                    on(unserved, forward).with_state(Arc::clone(relay))
                }
            };
            router = router.route(&path, handler);
        }
    }
    router
}

// the native create, upload and list handlers read the provider as the one path parameter, so the forwarded request matches the native router again
fn native_paths(provider: Provider) -> [NativePath; 4] {
    let prefix = provider.prefix();
    let owned = provider.owner().is_some();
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
            allowed: if owned { &ROUTE_METHODS } else { &FILE_METHODS },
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
            allowed: if owned {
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
pub(super) async fn forward(State(target): State<Arc<Router>>, mut request: Request) -> Response {
    request.extensions_mut().remove::<MatchedPath>();
    let Ok(response) = Router::clone(&target).oneshot(request).await;
    response
}

// only the native methods reach here; LiteLLM's HTTP routes never match a WebSocket scope, so an upgrade goes to the WebSocket route of a pass-through that has one, and its batches router takes a POST on {batch_id} only as {batch_id}/cancel of the decoded path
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
