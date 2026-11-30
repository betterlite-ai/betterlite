use axum::extract::Request;
use axum::http::{HeaderMap, header};
use indexmap::IndexMap;
use serde::Serialize;

use crate::mcp::oauth_browser::reply::cookies::parse_cookie_header;
use crate::mcp::oauth_routes::wire::{header_text, query_parameters};
use crate::request_host::RequestHost;

// The request facts create_request_copy hands a router hop; every map is a copy, never the request's own
pub struct RequestCopy {
    pub method: String,
    pub url: String,
    pub headers: IndexMap<String, String>,
    pub cookies: IndexMap<String, String>,
    pub query_params: IndexMap<String, String>,
}

// The record routes put in a 400 detail when a deployment in the path is not served by the model group
#[derive(Debug, Clone, Serialize)]
pub struct RelayRejection {
    pub error: String,
}

#[must_use]
pub fn create_request_copy(request: &Request) -> RequestCopy {
    RequestCopy {
        method: request.method().as_str().to_owned(),
        url: request_url(request),
        headers: request_headers(request.headers()),
        cookies: request_cookies(request.headers()),
        query_params: query_parameters(request.uri().query()),
    }
}

// Starlette's dict(request.headers): one lowercased name per pair, the first value of a repeated header
pub(super) fn request_headers(headers: &HeaderMap) -> IndexMap<String, String> {
    let mut copied = IndexMap::new();
    for name in headers.keys() {
        if let Some(text) = header_text(headers, name.as_str()) {
            copied.insert(name.as_str().to_owned(), text);
        }
    }
    copied
}

// request.cookies: every cookie header is parsed and a later header overwrites an earlier name
pub(super) fn request_cookies(headers: &HeaderMap) -> IndexMap<String, String> {
    let mut cookies = IndexMap::new();
    for value in headers.get_all(header::COOKIE) {
        for (name, cookie) in parse_cookie_header(value.as_bytes()) {
            cookies.insert(name, cookie);
        }
    }
    cookies
}

fn request_url(request: &Request) -> String {
    let host = RequestHost::read(request.uri(), request.headers());
    let target = request
        .uri()
        .path_and_query()
        .map_or("/", |parts| parts.as_str());
    if host.authority.is_empty() {
        return target.to_owned();
    }
    format!("{}://{}{target}", host.scheme, host.authority)
}
