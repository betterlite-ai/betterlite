use betterlite_vertex::endpoint_target::region::DEFAULT_LOCATION;
use http::HeaderMap;
use indexmap::IndexMap;
use secrecy::{ExposeSecret as _, SecretString};

use super::error::VertexLiveError;
use crate::vertex_passthrough_auth::base_url::passthrough_vertex_base_url;

pub const BIDI_PATH: &str = "/ws/google.cloud.aiplatform.v1.LlmBidiService/BidiGenerateContent";
pub const GOOG_HEADER_PREFIX: &str = "x-goog-";

// LiteLLM raises from get_vertex_base_url outside its try block, so an invalid location is an error, not the auth close
pub fn live_target(resolved_location: &str) -> Result<String, VertexLiveError> {
    let host_location = if resolved_location.is_empty() {
        DEFAULT_LOCATION
    } else {
        resolved_location
    };
    let base =
        passthrough_vertex_base_url(Some(host_location)).map_err(VertexLiveError::Location)?;
    let host = base
        .strip_prefix("https://")
        .unwrap_or(&base)
        .trim_end_matches('/');
    Ok(format!("wss://{host}{BIDI_PATH}"))
}

// header names arrive lower-cased, so a caller x-goog-user-project is dropped only when the gateway sends its own
#[must_use]
pub fn upstream_headers(
    token: &SecretString,
    project: &str,
    client: &HeaderMap,
) -> IndexMap<String, String> {
    let mut headers = IndexMap::new();
    headers.insert(
        "Authorization".to_owned(),
        format!("Bearer {}", token.expose_secret()),
    );
    headers.insert("Content-Type".to_owned(), "application/json".to_owned());
    if !project.is_empty() {
        headers.insert("x-goog-user-project".to_owned(), project.to_owned());
    }
    for name in client.keys() {
        let header = name.as_str();
        if !header.starts_with(GOOG_HEADER_PREFIX) || headers.contains_key(header) {
            continue;
        }
        // Starlette's dict(websocket.headers) keeps the first value of a repeated header
        let Some(value) = client.get(name).and_then(|first| first.to_str().ok()) else {
            tracing::debug!(
                header,
                "a caller x-goog header value is not visible ASCII, not forwarded"
            );
            continue;
        };
        headers.insert(header.to_owned(), value.to_owned());
    }
    headers
}
