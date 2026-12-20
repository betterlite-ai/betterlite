use super::{Denied, RouteScope, authorize, header_text};
use crate::auth::auth_errors::raised_exception;
use crate::auth::auth_identity::StageFailure;
use crate::auth::failures::stage_failure_response;
use crate::state::ServerState;
use axum::body::Body;
use axum::http::{HeaderMap, HeaderValue, Method, Request, header};
use betterlite_auth::auth_errors::conversion::AuthFailure;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use secrecy::SecretString;
use std::sync::Arc;
const POLICY_VIOLATION: u16 = 1008;
const FORBIDDEN: u16 = 403;
pub struct SocketRequest<'request> {
    pub headers: &'request HeaderMap,
    pub query: Option<&'request str>,
    pub scope_path: Option<&'request str>,
    pub root_path: Option<&'request str>,
    pub app_root_path: Option<&'request str>,
    pub body: Vec<u8>,
}
pub struct SocketDenied {
    pub close_code: Option<u16>,
    pub exception: SocketException,
}
pub enum SocketException {
    Http { status: u16, detail: String },
    WebSocket { code: u16 },
}
pub enum SocketAnswer {
    Authenticated(Box<UserAPIKeyAuth>),
    Denied(SocketDenied),
}
pub async fn authenticate(
    state: Arc<ServerState>,
    master: Option<SecretString>,
    socket: SocketRequest<'_>,
) -> SocketAnswer {
    let credential = match credential(socket.headers) {
        Ok(credential) => credential,
        Err(denied) => return SocketAnswer::Denied(denied),
    };
    let request = match synthetic_request(&state, socket, &credential) {
        Ok(request) => request,
        Err(denied) => return SocketAnswer::Denied(denied),
    };
    match Box::pin(authorize(state, master, request, stage_failure_response)).await {
        Ok(authenticated) => authenticated
            .extensions()
            .get::<UserAPIKeyAuth>()
            .map_or_else(
                || SocketAnswer::Denied(other("authentication returned no identity")),
                |token| SocketAnswer::Authenticated(Box::new(token.clone())),
            ),
        Err(denied) => classify(denied),
    }
}
fn synthetic_request(
    state: &Arc<ServerState>,
    socket: SocketRequest<'_>,
    credential: &str,
) -> Result<Request<Body>, SocketDenied> {
    let path = socket
        .scope_path
        .filter(|path| !path.is_empty())
        .unwrap_or("/");
    let uri = socket
        .query
        .filter(|query| !query.is_empty())
        .map_or_else(|| path.to_owned(), |query| format!("{path}?{query}"));
    let scope = RouteScope {
        path: socket.scope_path.unwrap_or_default().to_owned(),
        root_path: socket.root_path.map(str::to_owned),
        app_root_path: socket.app_root_path.map(str::to_owned),
    };
    let mut request = match Request::builder()
        .method(Method::GET)
        .uri(uri.as_str())
        .body(Body::from(socket.body))
    {
        Ok(request) => request,
        Err(_error) => {
            return Err(other("the WebSocket request URI is not valid"));
        }
    };
    *request.headers_mut() = socket.headers.clone();
    let custom_header_is_api_key = state
        .auth_headers
        .settings
        .custom_key_header_name
        .as_deref()
        .is_some_and(|name| name.eq_ignore_ascii_case("x-litellm-api-key"));
    if !custom_header_is_api_key {
        request.headers_mut().remove("x-litellm-api-key");
    }
    let Ok(value) = HeaderValue::from_bytes(format!("Bearer {credential}").as_bytes()) else {
        return Err(other("the WebSocket credential is not a header value"));
    };
    request.headers_mut().insert(header::AUTHORIZATION, value);
    request.extensions_mut().insert(scope);
    request.extensions_mut().insert(Arc::clone(state));
    Ok(request)
}
fn credential(headers: &HeaderMap) -> Result<String, SocketDenied> {
    if let Some(value) = header_text(headers, "authorization").filter(|text| !text.is_empty()) {
        let Some(token) = value.strip_prefix("Bearer ") else {
            return Err(SocketDenied {
                close_code: Some(POLICY_VIOLATION),
                exception: SocketException::Http {
                    status: FORBIDDEN,
                    detail: "Invalid Authorization header format".to_owned(),
                },
            });
        };
        return Ok(token.trim().to_owned());
    }
    if let Some(value) = header_text(headers, "api-key").filter(|text| !text.is_empty()) {
        return Ok(value);
    }
    let protocols = header_text(headers, "sec-websocket-protocol").unwrap_or_default();
    for protocol in protocols.split(',') {
        if let Some(token) = protocol.trim().strip_prefix("openai-insecure-api-key.") {
            return if token.is_empty() {
                Err(other("No API key provided"))
            } else {
                Ok(token.to_owned())
            };
        }
    }
    Err(other("No API key provided"))
}
fn other(detail: &str) -> SocketDenied {
    SocketDenied {
        close_code: Some(POLICY_VIOLATION),
        exception: SocketException::Http {
            status: FORBIDDEN,
            detail: detail.to_owned(),
        },
    }
}
fn classify(denied: Denied) -> SocketAnswer {
    let Some(failure) = denied.failure else {
        return SocketAnswer::Denied(other(""));
    };
    if invalid_virtual_key(&failure) {
        return SocketAnswer::Denied(SocketDenied {
            close_code: None,
            exception: SocketException::WebSocket {
                code: POLICY_VIOLATION,
            },
        });
    }
    let detail = failure_detail(&failure);
    tracing::error!(error = %detail, "the WebSocket credential was rejected");
    SocketAnswer::Denied(SocketDenied {
        close_code: Some(POLICY_VIOLATION),
        exception: SocketException::Http {
            status: FORBIDDEN,
            detail,
        },
    })
}
fn invalid_virtual_key(failure: &StageFailure) -> bool {
    let StageFailure::ResolvedKey(failed) = failure else {
        return false;
    };
    match failed.source.as_ref() {
        AuthFailure::Http {
            invalid_virtual_key,
            ..
        }
        | AuthFailure::Proxy {
            invalid_virtual_key,
            ..
        } => *invalid_virtual_key,
        AuthFailure::BudgetExceeded { .. }
        | AuthFailure::ModelAccessDenied { .. }
        | AuthFailure::Database(_)
        | AuthFailure::Other { .. } => false,
    }
}
fn failure_detail(failure: &StageFailure) -> String {
    if let StageFailure::ResolvedKey(failed) = failure {
        return failed.source.to_string();
    }
    raised_exception(failure).map_or_else(String::new, |exception| exception.message)
}
