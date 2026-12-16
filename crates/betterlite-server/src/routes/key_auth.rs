use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::extract::{Extension, Request, State};
use axum::http::{Extensions, HeaderMap, HeaderValue, Method, Uri, header};
use axum::middleware::{Next, from_fn, from_fn_with_state};
use axum::response::Response;
use betterlite_auth::passthrough::caller_headers::header_sets::MAPPED_ROUTE_CALLER_KEY_HEADER;
use betterlite_core::api::request_body::RequestBodyInput;
use betterlite_server_passthrough::passthrough_openai_routes::helpers::is_websocket_upgrade;
use percent_encoding::{AsciiSet, CONTROLS, utf8_percent_encode};
use secrecy::{ExposeSecret as _, SecretString};

use crate::auth::auth_context_sources::rewrite::RawBodyAvailable;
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
const FORM_MEDIA_TYPES: [&[u8]; 2] = [b"application/x-www-form-urlencoded", b"multipart/form-data"];

#[path = "key_auth/websocket_body.rs"]
mod websocket_body;

pub(crate) use websocket_body::WebSocketBody;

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
    request: Request,
    next: Next,
) -> Response {
    let Some(route) = websocket_route(&request) else {
        return auth_route_patterns::stage(State(settings), request, next).await;
    };
    let Some((socket, content)) = handshake(request, route) else {
        return empty_forbidden();
    };
    auth_route_patterns::run_auth_stage(
        settings,
        socket,
        next,
        |_failure| empty_forbidden(),
        AuthDenial::WebSocket(content),
    )
    .await
}

fn handshake(request: Request, route: String) -> Option<(Request, HeaderMap)> {
    let key = websocket_key(request.headers())?;
    let authorization = authorization_header(&key)?;
    let (mut parts, _body) = request.into_parts();
    let custom_header = configured_key_header(&parts.extensions);
    let keep_litellm_header =
        custom_header.is_some_and(|name| name.eq_ignore_ascii_case(LITELLM_API_KEY_HEADER));
    if !keep_litellm_header {
        parts.headers.remove(LITELLM_API_KEY_HEADER);
    }
    parts.headers.insert(header::AUTHORIZATION, authorization);
    mark_sensitive_headers(&mut parts.headers, custom_header);
    let (socket, input) = WebSocketBody::from_query(route, parts.uri.query(), &parts.headers)?;
    let mut content = HeaderMap::new();
    if !socket.raw_available
        && let header::Entry::Occupied(entry) = parts.headers.entry(header::CONTENT_TYPE)
    {
        let (field, values) = entry.remove_entry_mult();
        for value in values {
            content.append(field.clone(), value);
        }
    }
    // Dispatched credentials can reach admission without the rewrite stage.
    let bytes = input.body.clone();
    parts.extensions.insert(input);
    parts
        .extensions
        .insert(RawBodyAvailable(socket.raw_available));
    parts.extensions.insert(socket);
    Some((Request::from_parts(parts, Body::from(bytes)), content))
}

// Keep decoded delimiters inside the path and prevent a second percent decode in auth stages.
const PATH_ESCAPES: &AsciiSet = &CONTROLS
    .add(b' ')
    .add(b'?')
    .add(b'#')
    .add(b'%')
    .add(b'"')
    .add(b'<')
    .add(b'>')
    .add(b'`');

pub(super) fn use_decoded_route(request: &mut Request) -> Option<Uri> {
    let path = &request.extensions().get::<RequestBodyInput>()?.route_path;
    let original = request.uri().clone();
    if original.path() != path.as_str() {
        let mut target = utf8_percent_encode(path, PATH_ESCAPES).to_string();
        if let Some(query) = original.query() {
            target.push('?');
            target.push_str(query);
        }
        let mut parts = original.clone().into_parts();
        parts.path_and_query = Some(target.parse().ok()?);
        *request.uri_mut() = Uri::from_parts(parts).ok()?;
    }
    Some(original)
}

fn websocket_route(request: &Request) -> Option<String> {
    if request.method() != Method::GET || !is_websocket_upgrade(request) {
        return None;
    }
    decoded_route_path(request.uri().path()).filter(|path| is_websocket_path(path.as_str()))
}

fn configured_key_header(extensions: &Extensions) -> Option<&str> {
    let state = extensions.get::<Arc<ServerState>>()?;
    state
        .auth_headers
        .settings
        .custom_key_header_name
        .as_deref()
}

#[must_use]
pub fn is_form_content_type(content_type: &[u8]) -> bool {
    let mut pieces = content_type.split(|byte| *byte == b';');
    let name = latin1_trim(pieces.next().unwrap_or_default());
    if pieces.next().is_some() {
        FORM_MEDIA_TYPES.contains(&name)
    } else {
        FORM_MEDIA_TYPES
            .iter()
            .any(|expected| name.eq_ignore_ascii_case(expected))
    }
}

#[must_use]
pub fn websocket_key_from_sources(
    authorization: Option<&[u8]>,
    api_key: Option<&[u8]>,
    protocols: Option<&[u8]>,
) -> Option<SecretString> {
    if let Some(value) = authorization.filter(|value| !value.is_empty()) {
        return Some(SecretString::from(
            latin1_trim(value.strip_prefix(b"Bearer ")?)
                .iter()
                .map(|byte| char::from(*byte))
                .collect::<String>(),
        ));
    }
    if let Some(value) = api_key.filter(|value| !value.is_empty()) {
        return Some(SecretString::from(
            value
                .iter()
                .map(|byte| char::from(*byte))
                .collect::<String>(),
        ));
    }
    let selected = offered_protocols(protocols?)
        .find_map(|protocol| protocol.strip_prefix(KEY_PROTOCOL_PREFIX.as_bytes()))
        .filter(|token| !token.is_empty())?;
    Some(SecretString::from(
        selected
            .iter()
            .map(|byte| char::from(*byte))
            .collect::<String>(),
    ))
}

fn offered_protocols(value: &[u8]) -> impl Iterator<Item = &[u8]> {
    value
        .split(|byte| *byte == b',')
        .map(latin1_trim)
        .filter(|protocol| !protocol.is_empty())
}

// Pass-through handlers negotiate the first offer, so a credential must never reach that list.
pub(super) fn remove_key_protocols(headers: &mut HeaderMap) {
    let mut removed = false;
    let offered = headers
        .get_all(header::SEC_WEBSOCKET_PROTOCOL)
        .into_iter()
        .flat_map(|value| offered_protocols(value.as_bytes()))
        .filter(|protocol| {
            let credential = protocol.starts_with(KEY_PROTOCOL_PREFIX.as_bytes());
            removed |= credential;
            !credential
        })
        .collect::<Vec<_>>();
    if !removed {
        return;
    }
    let remaining = offered.join(&b',');
    headers.remove(header::SEC_WEBSOCKET_PROTOCOL);
    if !remaining.is_empty()
        && let Ok(mut value) = HeaderValue::from_bytes(&remaining)
    {
        value.set_sensitive(true);
        headers.insert(header::SEC_WEBSOCKET_PROTOCOL, value);
    }
}

fn websocket_key(headers: &HeaderMap) -> Option<SecretString> {
    let authorization = headers
        .get(header::AUTHORIZATION.as_str())
        .map(HeaderValue::as_bytes);
    let api_key = headers.get("api-key").map(HeaderValue::as_bytes);
    let protocols = headers
        .get("sec-websocket-protocol")
        .map(HeaderValue::as_bytes);
    websocket_key_from_sources(authorization, api_key, protocols)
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
        ) || name.as_str() == MAPPED_ROUTE_CALLER_KEY_HEADER
            || custom_header.is_some_and(|custom| name.as_str().eq_ignore_ascii_case(custom));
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
