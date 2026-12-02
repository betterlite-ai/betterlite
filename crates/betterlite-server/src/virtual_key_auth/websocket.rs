use std::sync::Arc;

use axum::body::Body;
use axum::http::{HeaderMap, HeaderValue, Method, Request, header};
use betterlite_auth::auth_errors::conversion::AuthFailure;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use secrecy::SecretString;

use super::{Denied, RouteScope, authorize, header_text};
use crate::auth::auth_errors::raised_exception;
use crate::auth::auth_identity::StageFailure;
use crate::auth::failures::stage_failure_response;
use crate::state::ServerState;

const POLICY_VIOLATION: u16 = 1008;
const FORBIDDEN: u16 = 403;

// The connection facts the WebSocket adapters pass; B1004 supplies the model body, whose default is query.model.
pub(crate) struct SocketRequest<'request> {
    pub headers: &'request HeaderMap,
    pub query: Option<&'request str>,
    pub scope_path: Option<&'request str>,
    pub root_path: Option<&'request str>,
    pub app_root_path: Option<&'request str>,
    pub body: Vec<u8>,
}

pub(crate) struct SocketDenied {
    // the connection closes with this code before the HTTP exception is raised, when LiteLLM closes explicitly
    pub close_code: Option<u16>,
    pub exception: SocketException,
}

pub(crate) enum SocketException {
    Http { status: u16, detail: String },
    WebSocket { code: u16 },
}

pub(crate) enum SocketAnswer {
    Authenticated(Box<UserAPIKeyAuth>),
    Denied(SocketDenied),
}

// user_api_key_auth_websocket_for_model: the credential comes from Authorization, api-key or the subprotocol, then root auth.
pub(crate) async fn authenticate(
    state: Arc<ServerState>,
    master: Option<SecretString>,
    socket: SocketRequest<'_>,
) -> SocketAnswer {
    let credential = match credential(socket.headers) {
        Ok(credential) => credential,
        Err(denied) => return SocketAnswer::Denied(denied),
    };
    let path = match socket.scope_path {
        Some(path) if !path.is_empty() => path,
        _ => "/",
    };
    let uri = match socket.query {
        Some(query) if !query.is_empty() => format!("{path}?{query}"),
        _ => path.to_owned(),
    };
    // route lookup reads scope.path, so a poisoned Host header cannot move the request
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
            return SocketAnswer::Denied(other("the WebSocket request URI is not valid"));
        }
    };
    *request.headers_mut() = socket.headers.clone();
    let Ok(value) = HeaderValue::from_bytes(format!("Bearer {credential}").as_bytes()) else {
        return SocketAnswer::Denied(other("the WebSocket credential is not a header value"));
    };
    request.headers_mut().insert(header::AUTHORIZATION, value);
    request.extensions_mut().insert(scope);
    request.extensions_mut().insert(Arc::clone(&state));
    match authorize(state, master, request, stage_failure_response).await {
        Ok(authenticated) => match authenticated.extensions().get::<UserAPIKeyAuth>() {
            Some(token) => SocketAnswer::Authenticated(Box::new(token.clone())),
            None => SocketAnswer::Denied(other("authentication returned no identity")),
        },
        Err(denied) => classify(denied),
    }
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
                Err(missing())
            } else {
                Ok(token.to_owned())
            };
        }
    }
    Err(missing())
}

fn missing() -> SocketDenied {
    other("No API key provided")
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

// An invalid virtual key is the WebSocketException path: it closes with 1008 but adds no log or explicit close.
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

// str(error): an auth failure prints as Starlette's "status: detail", a ProxyException as its message.
fn failure_detail(failure: &StageFailure) -> String {
    if let StageFailure::ResolvedKey(failed) = failure {
        return failed.source.to_string();
    }
    raised_exception(failure).map_or_else(String::new, |exception| exception.message)
}
