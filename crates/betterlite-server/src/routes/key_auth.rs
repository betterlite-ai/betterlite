use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::extract::{Extension, Request, State};
use axum::http::{HeaderMap, HeaderValue, Method, header};
use axum::middleware::{Next, from_fn, from_fn_with_state};
use axum::response::Response;
use betterlite_core::api::deepgram::listen_metadata::query::decode_listen_query;
use betterlite_core::api::realtime_contracts::cache::RealtimeRequestBodyCache;
use betterlite_core::api::request_body::{MediaTypeKind, classify_media_type};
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

const DEEPGRAM_LISTEN_PATHS: [&str; 2] = ["/deepgram/v1/listen", "/deepgram/listen"];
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
    let route = decoded_route_path(request.uri().path());
    let websocket = request.method() == Method::GET
        && is_websocket_upgrade(&request)
        && route.as_deref().is_some_and(is_websocket_path);
    if !websocket {
        return auth_route_patterns::stage(State(settings), request, next).await;
    }
    if has_form_content_type(request.headers()) {
        return empty_forbidden();
    }
    let Some(key) = websocket_key(request.headers()) else {
        return empty_forbidden();
    };
    let Some(authorization) = authorization_header(&key) else {
        return empty_forbidden();
    };
    let custom_header = apply_key_header_policy(&mut request);
    let model = query_model(route.as_deref(), request.uri().query());
    let body = RealtimeRequestBodyCache::new().body(model.as_deref());
    *request.body_mut() = Body::from(body);
    request
        .headers_mut()
        .insert(header::AUTHORIZATION, authorization);
    mark_sensitive_headers(request.headers_mut(), custom_header.as_deref());
    auth_route_patterns::run_auth_stage(
        settings,
        request,
        next,
        websocket_failure_response,
        AuthDenial::WebSocket,
    )
    .await
}

fn has_form_content_type(headers: &HeaderMap) -> bool {
    headers.get_all(header::CONTENT_TYPE).iter().any(|value| {
        value
            .to_str()
            .is_ok_and(|content_type| classify_media_type(content_type) == MediaTypeKind::Form)
    })
}

fn apply_key_header_policy(request: &mut Request) -> Option<String> {
    let custom_header = request
        .extensions()
        .get::<Arc<ServerState>>()
        .and_then(|state| state.auth_headers.settings.custom_key_header_name.clone());
    let keep_litellm_header = custom_header
        .as_deref()
        .is_some_and(|name| name.eq_ignore_ascii_case(LITELLM_API_KEY_HEADER));
    if !keep_litellm_header {
        request.headers_mut().remove(LITELLM_API_KEY_HEADER);
    }
    custom_header
}

fn query_model(route: Option<&str>, query: Option<&str>) -> Option<String> {
    let search = query.unwrap_or_default();
    if route.is_some_and(|path| DEEPGRAM_LISTEN_PATHS.contains(&path)) {
        return Some(
            decode_listen_query(search.as_bytes())
                .requested_model()
                .to_owned(),
        );
    }
    form_urlencoded::parse(search.as_bytes())
        .filter(|(name, _value)| name == "model")
        .map(|(_name, value)| value.into_owned())
        .last()
}

fn websocket_key(headers: &HeaderMap) -> Option<SecretString> {
    if let Some(value) = headers
        .get(header::AUTHORIZATION.as_str())
        .filter(|value| !value.as_bytes().is_empty())
    {
        let token = value.as_bytes().strip_prefix(b"Bearer ")?;
        return Some(latin1_secret(latin1_trim(token)));
    }
    if let Some(value) = headers
        .get("api-key")
        .filter(|value| !value.as_bytes().is_empty())
    {
        return Some(latin1_secret(value.as_bytes()));
    }
    let protocols = headers.get("sec-websocket-protocol")?;
    protocols
        .as_bytes()
        .split(|byte| *byte == b',')
        .map(latin1_trim)
        .find_map(|protocol| protocol.strip_prefix(KEY_PROTOCOL_PREFIX.as_bytes()))
        .filter(|token| !token.is_empty())
        .map(latin1_secret)
}

fn latin1_trim(bytes: &[u8]) -> &[u8] {
    let start = bytes
        .iter()
        .position(|byte| !char::from(*byte).is_whitespace())
        .unwrap_or(bytes.len());
    let end = bytes
        .iter()
        .rposition(|byte| !char::from(*byte).is_whitespace())
        .map_or(start, |last| last.saturating_add(1));
    bytes.get(start..end).unwrap_or_default()
}

fn latin1_secret(bytes: &[u8]) -> SecretString {
    SecretString::from(
        bytes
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
    HeaderValue::from_bytes(&bytes).ok()
}

fn mark_sensitive_headers(headers: &mut HeaderMap, custom_header: Option<&str>) {
    for (name, value) in headers.iter_mut() {
        let credential = matches!(
            name.as_str(),
            "authorization" | "api-key" | "sec-websocket-protocol"
        ) || custom_header
            .is_some_and(|custom| name.as_str().eq_ignore_ascii_case(custom));
        if credential {
            value.set_sensitive(true);
        }
    }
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
