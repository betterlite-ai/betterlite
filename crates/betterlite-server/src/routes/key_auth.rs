use std::borrow::Cow;
use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::extract::{Extension, Request, State};
use axum::http::{HeaderMap, HeaderValue, Method, header};
use axum::middleware::{Next, from_fn, from_fn_with_state};
use axum::response::Response;
use betterlite_core::api::realtime_contracts::cache::RealtimeRequestBodyCache;
use betterlite_server_passthrough::passthrough_openai_routes::helpers::is_websocket_upgrade;
use secrecy::{ExposeSecret as _, SecretString};

use crate::auth::auth_identity::StageFailure;
use crate::auth::auth_route_patterns::{self, AuthDenial, AuthSettings, empty_forbidden};
use crate::auth::route_match::{self, decoded_route_path};
use crate::state::ServerState;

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
const LITELLM_API_KEY_HEADER: &str = "x-litellm-api-key";

pub fn with_key_auth(router: Router, state: &Arc<ServerState>) -> Router {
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
        return empty_forbidden();
    };
    let Some(authorization) = authorization_header(&key) else {
        return empty_forbidden();
    };
    let state = request.extensions().get::<Arc<ServerState>>().cloned();
    if !state.as_deref().is_some_and(custom_header_is_api_key) {
        request.headers_mut().remove(LITELLM_API_KEY_HEADER);
    }
    let model = query_model(request.uri().query());
    let body = RealtimeRequestBodyCache::new().body(model.as_deref());
    *request.body_mut() = Body::from(body);
    request.headers_mut().remove(header::CONTENT_LENGTH);
    request
        .headers_mut()
        .insert(header::AUTHORIZATION, authorization);
    auth_route_patterns::run_auth_stage(
        settings,
        request,
        next,
        websocket_failure_response,
        AuthDenial::WebSocket,
    )
    .await
}

fn custom_header_is_api_key(state: &ServerState) -> bool {
    state
        .auth_headers
        .settings
        .custom_key_header_name
        .as_deref()
        .is_some_and(|name| name.eq_ignore_ascii_case(LITELLM_API_KEY_HEADER))
}

fn query_model(query: Option<&str>) -> Option<String> {
    form_urlencoded::parse(query.unwrap_or_default().as_bytes())
        .filter(|(name, _value)| name == "model")
        .map(|(_name, value)| value.into_owned())
        .last()
}

fn websocket_key(headers: &HeaderMap) -> Option<SecretString> {
    if let Some(value) = headers
        .get(header::AUTHORIZATION.as_str())
        .filter(|value| !value.as_bytes().is_empty())
    {
        let text = header_text(value);
        let token = text.strip_prefix("Bearer ")?;
        return Some(SecretString::from(token.trim().to_owned()));
    }
    if let Some(value) = headers
        .get("api-key")
        .filter(|value| !value.as_bytes().is_empty())
    {
        return Some(SecretString::from(header_text(value).into_owned()));
    }
    let protocols = headers.get("sec-websocket-protocol")?;
    let text = header_text(protocols);
    text.split(',')
        .map(str::trim)
        .find_map(|protocol| protocol.strip_prefix(KEY_PROTOCOL_PREFIX))
        .filter(|token| !token.is_empty())
        .map(|token| SecretString::from(token.to_owned()))
}

fn header_text(value: &HeaderValue) -> Cow<'_, str> {
    if let Ok(text) = value.to_str() {
        return Cow::Borrowed(text);
    }
    Cow::Owned(
        value
            .as_bytes()
            .iter()
            .map(|byte| char::from(*byte))
            .collect::<String>(),
    )
}

fn authorization_header(key: &SecretString) -> Option<HeaderValue> {
    let mut bytes = b"Bearer ".to_vec();
    for character in key.expose_secret().chars() {
        bytes.push(u8::try_from(u32::from(character)).ok()?);
    }
    let mut value = HeaderValue::from_bytes(&bytes).ok()?;
    value.set_sensitive(true);
    Some(value)
}

pub(crate) fn is_websocket_path(path: &str) -> bool {
    WEBSOCKET_PATHS.contains(&path)
        || path.starts_with("/openai/")
        || path.starts_with("/openai_passthrough/")
}

fn websocket_failure_response(failure: &StageFailure) -> Response {
    tracing::debug!(?failure, "the WebSocket key check was rejected");
    empty_forbidden()
}
