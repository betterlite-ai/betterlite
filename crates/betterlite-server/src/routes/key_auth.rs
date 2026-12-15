use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::extract::{Extension, Request, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::middleware::{Next, from_fn, from_fn_with_state};
use axum::response::Response;
use betterlite_server_passthrough::passthrough_openai_routes::helpers::is_websocket_upgrade;

use crate::auth::auth_identity::StageFailure;
use crate::auth::auth_route_patterns::{self, AuthSettings};
use crate::auth::route_match::{self, decoded_route_path};
use crate::state::ServerState;

mod tests;

const WEBSOCKET_PATHS: [&str; 8] = [
    "/v1/realtime",
    "/realtime",
    "/openai/v1/realtime",
    "/v1/responses",
    "/responses",
    "/vertex_ai/live",
    "/deepgram/v1/listen",
    "/deepgram/listen",
];

const KEY_PROTOCOL_PREFIX: &str = "openai-insecure-api-key.";

pub(crate) fn with_key_auth(router: Router, state: &Arc<ServerState>) -> Router {
    let auth = AuthSettings {
        master_key: state.config.general_settings.master_key.clone(),
        routes: state.config.sections.auth_route_patterns.clone(),
    };
    router
        .layer(from_fn_with_state(auth, http_auth_stage))
        .layer(from_fn(route_match::stage))
        .layer(Extension(Arc::clone(state)))
}

pub(crate) async fn http_auth_stage(
    State(settings): State<AuthSettings>,
    mut request: Request,
    next: Next,
) -> Response {
    let websocket_route = decoded_route_path(request.uri().path())
        .as_deref()
        .is_some_and(is_websocket_path);
    let websocket =
        request.method() == Method::GET && is_websocket_upgrade(&request) && websocket_route;
    if !websocket {
        return auth_route_patterns::stage(State(settings), request, next).await;
    }
    let Some(key) = websocket_key(request.headers()) else {
        return websocket_rejection();
    };
    let Ok(authorization) = HeaderValue::from_bytes(format!("Bearer {key}").as_bytes()) else {
        return websocket_rejection();
    };
    request
        .headers_mut()
        .insert(header::AUTHORIZATION, authorization);
    auth_route_patterns::run_auth_stage(settings, request, next, websocket_failure_response).await
}

fn websocket_key(headers: &HeaderMap) -> Option<String> {
    if let Some(value) =
        header_text(headers, header::AUTHORIZATION.as_str()).filter(|text| !text.is_empty())
    {
        return value
            .strip_prefix("Bearer ")
            .map(|token| token.trim().to_owned());
    }
    if let Some(value) = header_text(headers, "api-key").filter(|text| !text.is_empty()) {
        return Some(value);
    }
    let protocols = header_text(headers, "sec-websocket-protocol")?;
    protocols
        .split(',')
        .map(str::trim)
        .find_map(|protocol| protocol.strip_prefix(KEY_PROTOCOL_PREFIX))
        .filter(|token| !token.is_empty())
        .map(str::to_owned)
}

fn header_text(headers: &HeaderMap, name: &str) -> Option<String> {
    headers
        .get(name)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned)
}

fn is_websocket_path(path: &str) -> bool {
    WEBSOCKET_PATHS.contains(&path)
        || path.starts_with("/openai/")
        || path.starts_with("/openai_passthrough/")
}

// uvicorn closes a WebSocket handshake before accept with an empty 403
fn websocket_rejection() -> Response {
    let mut response = Response::new(Body::empty());
    *response.status_mut() = StatusCode::FORBIDDEN;
    response
}

fn websocket_failure_response(failure: &StageFailure) -> Response {
    tracing::debug!(?failure, "the WebSocket key check was rejected");
    websocket_rejection()
}
