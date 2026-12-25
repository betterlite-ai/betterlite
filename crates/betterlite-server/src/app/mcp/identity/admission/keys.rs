mod tests;

use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, Weak};

use axum::body::{Body, to_bytes};
use axum::extract::ConnectInfo;
use axum::http::{HeaderValue, Request, header};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::settings::JsonValue;
use betterlite_server_mcp::mcp::live_admission::AdmissionRequest;
use betterlite_server_mcp::mcp::request_admission::{AuthFailure, KeyAuthenticator};
use secrecy::SecretString;
use serde::Deserialize;

use crate::auth::failures::stage_failure_response;
use crate::state::ServerState;
use crate::virtual_key_auth::{Denied, authorize};

// user_api_key_auth(api_key=...) reads no other credential, so the MCP request's own key headers never reach the builder
const KEY_HEADERS: [&str; 5] = [
    "x-litellm-api-key",
    "api-key",
    "x-api-key",
    "x-goog-api-key",
    "ocp-apim-subscription-key",
];
// a denial is one buffered JSON error, far below this
const ANSWER_LIMIT: usize = 64 * 1024;
const SERVER_GONE: &str = "the proxy server is shutting down";
const NO_IDENTITY: &str = "authentication returned no identity";

// user_api_key_auth(api_key=..., request=...) over the proxy's own key auth, on the MCP request with that key
pub struct ServerKeys {
    // weak, since the MCP state lives inside the server state it reads
    pub state: Weak<ServerState>,
    pub master: Option<SecretString>,
}

// the two exceptions user_api_key_auth raises, as their answers carry them: ProxyException's error, HTTPException's detail
#[derive(Deserialize)]
struct RaisedAnswer {
    error: Option<RaisedError>,
    detail: Option<JsonValue>,
}

#[derive(Deserialize)]
struct RaisedError {
    message: String,
    code: Option<String>,
}

impl KeyAuthenticator for ServerKeys {
    async fn authenticate(
        &self,
        api_key: &str,
        request: &AdmissionRequest,
    ) -> Result<UserAPIKeyAuth, AuthFailure> {
        let state = self
            .state
            .upgrade()
            .ok_or_else(|| AuthFailure::Unclassified(SERVER_GONE.to_owned()))?;
        let rebuilt = key_request(&state, api_key, request)?;
        let admitted = match Box::pin(authorize(
            state,
            self.master.clone(),
            rebuilt,
            stage_failure_response,
        ))
        .await
        {
            Ok(admitted) => admitted,
            Err(denied) => return Err(raised(denied).await),
        };
        admitted
            .extensions()
            .get::<UserAPIKeyAuth>()
            .cloned()
            .ok_or_else(|| AuthFailure::Unclassified(NO_IDENTITY.to_owned()))
    }
}

fn key_request(
    state: &Arc<ServerState>,
    api_key: &str,
    request: &AdmissionRequest,
) -> Result<Request<Body>, AuthFailure> {
    let mut rebuilt = Request::builder()
        .method(request.method.clone())
        .uri(request.route.as_str())
        .body(Body::from(request.body.clone()))
        .map_err(|error| AuthFailure::Unclassified(error.to_string()))?;
    let mut headers = request.headers.clone();
    let custom = state
        .auth_headers
        .settings
        .custom_key_header_name
        .as_deref();
    for name in KEY_HEADERS {
        // the builder reads litellm_key_header_name off the request itself, so the configured one stays
        if custom.is_none_or(|configured| !configured.eq_ignore_ascii_case(name)) {
            headers.remove(name);
        }
    }
    let credential = HeaderValue::from_str(api_key)
        .map_err(|error| AuthFailure::Unclassified(error.to_string()))?;
    headers.insert(header::AUTHORIZATION, credential);
    *rebuilt.headers_mut() = headers;
    rebuilt.extensions_mut().insert(Arc::clone(state));
    // the stages that trust a proxy read the direct peer; a host that is no IP address matches no range, as no peer does
    if let Some(ip) = request
        .client_ip
        .as_deref()
        .and_then(|host| host.parse::<IpAddr>().ok())
    {
        rebuilt
            .extensions_mut()
            .insert(ConnectInfo(SocketAddr::new(ip, 0)));
    }
    Ok(rebuilt)
}

// the fallback arms catch only HTTPException and ProxyException, so an answer shaped as neither stays unclassified
async fn raised(denied: Denied) -> AuthFailure {
    let (parts, body) = denied.response.into_parts();
    let Ok(bytes) = to_bytes(body, ANSWER_LIMIT).await else {
        return AuthFailure::Unclassified(parts.status.to_string());
    };
    let answer = serde_json::from_slice::<RaisedAnswer>(&bytes).ok();
    match answer {
        Some(RaisedAnswer {
            error: Some(error), ..
        }) => AuthFailure::Proxy {
            code: error.code,
            message: error.message,
        },
        Some(RaisedAnswer {
            error: None,
            detail: Some(detail),
        }) => AuthFailure::Http {
            status: parts.status.as_u16(),
            detail,
            headers: parts
                .headers
                .iter()
                .filter(|(name, _value)| {
                    **name != header::CONTENT_TYPE && **name != header::CONTENT_LENGTH
                })
                .filter_map(|(name, value)| {
                    let text = value.to_str().ok()?;
                    Some((name.to_string(), text.to_owned()))
                })
                .collect(),
        },
        Some(RaisedAnswer {
            error: None,
            detail: None,
        })
        | None => AuthFailure::Unclassified(
            str::from_utf8(&bytes).map_or_else(|_binary| parts.status.to_string(), str::to_owned),
        ),
    }
}
