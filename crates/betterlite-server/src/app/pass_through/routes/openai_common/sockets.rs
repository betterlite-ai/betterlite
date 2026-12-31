use std::sync::Arc;

use async_trait::async_trait;
use axum::Router;
use axum::extract::{MatchedPath, RawPathParams, Request, State};
use axum::http::{Method, StatusCode};
use axum::middleware::Next;
use axum::response::Response;
use axum::routing::{MethodFilter, any, get, on};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_auth::route_match::canonical::decoded_route_path;
use betterlite_models::source::CatalogStore;
use betterlite_server_passthrough::passthrough_common_routes::alias::openai_alias_route;
use betterlite_server_passthrough::passthrough_common_routes::router::CommonRoutesDeps;
use betterlite_server_passthrough::passthrough_deepgram_ws::{
    DeepgramDeps, ModelAuth, ModelSocketAuth, deepgram_listen_route,
};
use betterlite_server_passthrough::passthrough_openai_routes::helpers::is_websocket_upgrade;
use betterlite_server_passthrough::passthrough_openai_routes::router::OpenAiRouterDeps;
use betterlite_server_passthrough::passthrough_openai_routes::socket::{
    RouteSocket, SocketAuth, SocketRoute, SocketServePort,
};
use betterlite_server_passthrough::passthrough_openai_routes::websocket::{
    OpenAiWebSocketDeps, openai_websocket_route,
};
use percent_encoding::percent_decode_str;

use super::native::ROUTE_METHODS;
use crate::api::realtime_websocket_route::PATHS as REALTIME_PATHS;
use crate::error_body::json_error;

const MISSING_AUTHENTICATION: &str = "the request was not authenticated";

const BUT_POST: MethodFilter = MethodFilter::GET
    .or(MethodFilter::PUT)
    .or(MethodFilter::DELETE)
    .or(MethodFilter::PATCH);
const BUT_GET: MethodFilter = MethodFilter::POST
    .or(MethodFilter::PUT)
    .or(MethodFilter::DELETE)
    .or(MethodFilter::PATCH);
const BUT_READS: MethodFilter = MethodFilter::POST
    .or(MethodFilter::PUT)
    .or(MethodFilter::PATCH);
// GET and DELETE on these names reach LiteLLM's /v1/responses/{response_id} routes, and here the native static path answers them
const WRITES: MethodFilter = MethodFilter::PUT.or(MethodFilter::PATCH);

// FastAPI tries the native /openai routes before /openai/{endpoint:path} and falls through on a method mismatch, while axum picks the path first, so each native path takes the methods its handler lacks
const NATIVE_PATHS: [(&str, MethodFilter); 14] = [
    ("/openai/v1/responses", BUT_POST),
    ("/openai/v1/responses/{response_id}", BUT_READS),
    ("/openai/v1/responses/{response_id}/input_items", BUT_GET),
    ("/openai/v1/responses/{response_id}/cancel", BUT_POST),
    ("/openai/v1/responses/compact", WRITES),
    ("/openai/v1/responses/input_tokens", WRITES),
    ("/openai/v1/realtime", BUT_GET),
    ("/openai/v1/realtime/calls", BUT_POST),
    ("/openai/v1/realtime/client_secrets", BUT_POST),
    ("/openai/v1/realtime/transcription_sessions", BUT_POST),
    ("/openai/deployments/{model}/chat/completions", BUT_POST),
    ("/openai/deployments/{model}/completions", BUT_POST),
    ("/openai/deployments/{model}/embeddings", BUT_POST),
    ("/openai/deployments/{model}/{*rest}", BUT_POST),
];

const RELAY_PATHS: [&str; 9] = [
    "/cohere/{*endpoint}",
    "/mistral/{*endpoint}",
    "/typesafe/{*endpoint}",
    "/openrouter/{*endpoint}",
    "/anthropic/{*endpoint}",
    "/cursor/{*endpoint}",
    "/openai_passthrough/{*endpoint}",
    "/openai/{*endpoint}",
    "/nvidia_nim/{*endpoint}",
];
const OPENAI_PREFIXES: [&str; 2] = ["/openai_passthrough/", "/openai/"];
const LISTEN_PATHS: [&str; 2] = ["/deepgram/listen", "/deepgram/v1/listen"];
const LISTEN_METHODS: [&str; 1] = ["GET"];

// the relays take the five methods and the Deepgram paths only the socket GET, so route_match refuses another method and starts the intake deadline ahead of the application's key auth
pub(crate) fn relay_methods(path: &MatchedPath) -> Option<&'static [&'static str]> {
    let template = path.as_str();
    if RELAY_PATHS.contains(&template) {
        return Some(&ROUTE_METHODS);
    }
    if LISTEN_PATHS.contains(&template) {
        return Some(&LISTEN_METHODS);
    }
    None
}

// Only the methods missing from native templates use the relay's admission path.
pub(crate) fn shares_intake(template: &str, method: &Method) -> bool {
    let Ok(asked) = MethodFilter::try_from(method.clone()) else {
        return false;
    };
    NATIVE_PATHS
        .iter()
        .any(|(path, methods)| *path == template && methods.or(asked) == *methods)
}

// Native methods and escaped provider templates need the same upload and key lookup deadline as the relay.
pub(crate) fn native_intake(template: &str, path: &str) -> bool {
    let provider = path.split('/').nth(1).unwrap_or_default();
    NATIVE_PATHS
        .iter()
        .any(|(native, _methods)| *native == template)
        || (template.starts_with("/{provider}/") && provider.contains('%'))
}

// Match the path WebSocket auth saw, even when an escaped slash left axum on a generic HTTP template.
pub(super) async fn upgrade_first(
    State(deps): State<Arc<SocketRoutes>>,
    request: Request,
    next: Next,
) -> Response {
    let raw = request.uri().path();
    if request.method() == Method::GET
        && !REALTIME_PATHS.contains(&raw)
        && is_websocket_upgrade(&request)
        && let Some(path) = decoded_route_path(raw)
        && let Some(endpoint) = OPENAI_PREFIXES
            .iter()
            .find_map(|prefix| path.strip_prefix(prefix))
    {
        return serve_upgrade(deps, request, endpoint.to_owned()).await;
    }
    next.run(request).await
}

pub struct SocketRoutes {
    pub common: Arc<CommonRoutesDeps>,
    pub openai: OpenAiRouterDeps,
    pub catalog: Arc<CatalogStore>,
}

// Starlette tells a WebSocket scope from an HTTP one on /openai_passthrough; axum's one GET handler reads the upgrade headers
pub fn socket_router(deps: Arc<SocketRoutes>) -> Router {
    let mut router = Router::new()
        .route("/openai_passthrough/{*endpoint}", get(openai_endpoint))
        .route("/deepgram/listen", get(deepgram_listen))
        .route("/deepgram/v1/listen", get(deepgram_listen));
    for (path, methods) in NATIVE_PATHS {
        router = router.route(path, on(methods, openai_endpoint));
    }
    router.with_state(deps)
}

// the tail after the route's prefix, decoded the way FastAPI's {endpoint:path} gives it
pub(super) fn decoded_endpoint(request: &Request, prefixes: &[&str]) -> String {
    let path = request.uri().path();
    let tail = prefixes
        .iter()
        .find_map(|prefix| path.strip_prefix(prefix))
        .unwrap_or_default();
    percent_decode_str(tail).decode_utf8_lossy().into_owned()
}

// an upgrade or a method the native routes refuse on an /openai files or batches path, which carries a parameter of its own
pub fn openai_fallthrough(deps: Arc<SocketRoutes>) -> Router {
    Router::new()
        .route("/openai/{*endpoint}", any(openai_endpoint))
        .with_state(deps)
}

// RawPathParams refuses a path parameter that is not UTF-8 as axum's Path does, so the decoded tail is the endpoint FastAPI reads
async fn openai_endpoint(
    State(deps): State<Arc<SocketRoutes>>,
    _params: RawPathParams,
    request: Request,
) -> Response {
    let endpoint = decoded_endpoint(&request, &OPENAI_PREFIXES);
    if request.method() == Method::GET && is_websocket_upgrade(&request) {
        return serve_upgrade(deps, request, endpoint).await;
    }
    match request.extensions().get::<UserAPIKeyAuth>().cloned() {
        Some(key) => openai_alias_route(&deps.common, &endpoint, request, &key).await,
        None => unauthenticated(),
    }
}

async fn serve_keyed(
    sockets: &dyn SocketServePort,
    request: Request,
    route: SocketRoute,
) -> Response {
    let Some(key) = request.extensions().get::<UserAPIKeyAuth>().cloned() else {
        return unauthenticated();
    };
    sockets
        .serve(request, SocketAuth::Key(Box::new(key)), route)
        .await
}

async fn serve_upgrade(deps: Arc<SocketRoutes>, request: Request, endpoint: String) -> Response {
    let sockets = Arc::clone(&deps.openai.sockets);
    let route: SocketRoute = Box::new(move |socket, served| {
        Box::pin(async move { openai_socket(&deps.openai, &endpoint, socket, served).await })
    });
    serve_keyed(sockets.as_ref(), request, route).await
}

async fn openai_socket(
    deps: &OpenAiRouterDeps,
    endpoint: &str,
    socket: Arc<dyn RouteSocket>,
    served: Option<UserAPIKeyAuth>,
) -> Response {
    let websocket = OpenAiWebSocketDeps {
        relay: deps.relay.as_ref(),
        credentials: deps.credentials.as_ref(),
        settings: &deps.settings,
        allowlists: deps.allowlists.as_ref(),
    };
    Box::pin(openai_websocket_route(socket, served, endpoint, websocket)).await
}

// the key auth stage already checked the key against the model the listen query asks for
async fn deepgram_listen(State(deps): State<Arc<SocketRoutes>>, request: Request) -> Response {
    let sockets = Arc::clone(&deps.openai.sockets);
    let route: SocketRoute = Box::new(move |socket, served| {
        Box::pin(async move {
            let listen = DeepgramDeps {
                sockets: Arc::clone(&deps.openai.sockets),
                auth: Arc::new(ServedKey(served)),
                relay: Arc::clone(&deps.openai.relay),
                credentials: Arc::clone(&deps.openai.credentials),
                catalog: Arc::clone(&deps.catalog.load().catalog),
            };
            deepgram_listen_route(socket, &listen).await
        })
    });
    serve_keyed(sockets.as_ref(), request, route).await
}

// deepgram_listen_user_api_key_auth's answer, which the socket port hands over as the served key
pub struct ServedKey(pub Option<UserAPIKeyAuth>);

#[async_trait]
impl ModelSocketAuth for ServedKey {
    async fn authenticate(&self, _socket: &dyn RouteSocket, _model: &str) -> ModelAuth {
        self.0
            .clone()
            .map_or(ModelAuth::Closed, |key| ModelAuth::Key(Box::new(key)))
    }
}

pub(super) fn unauthenticated() -> Response {
    json_error(
        StatusCode::INTERNAL_SERVER_ERROR,
        MISSING_AUTHENTICATION,
        "internal_server_error",
        "500",
    )
}
