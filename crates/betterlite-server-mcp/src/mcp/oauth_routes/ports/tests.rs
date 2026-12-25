#![cfg(test)]

use std::net::SocketAddr;

use axum::extract::ConnectInfo;
use axum::http::{HeaderValue, Method, Request, header};

use crate::mcp::oauth_routes::wire::request_snapshot;

#[test]
fn the_request_parts_keep_the_method_uri_headers_and_peer() {
    let mut request = Request::builder()
        .method(Method::POST)
        .uri("/v1/mcp/server/oauth/test-oauth-1/token?grant_type=authorization_code")
        .body(())
        .expect("the probe request builds");
    let peer: SocketAddr = "203.0.113.7:51423".parse().expect("the peer parses");
    request.extensions_mut().insert(ConnectInfo(peer));
    request.headers_mut().insert(
        header::AUTHORIZATION,
        HeaderValue::from_static("Bearer sk-probe"),
    );
    let (parts, ()) = request.into_parts();
    let snapshot = request_snapshot(&parts);
    assert_eq!(snapshot.method, "POST");
    assert_eq!(
        snapshot.uri.path(),
        "/v1/mcp/server/oauth/test-oauth-1/token"
    );
    assert_eq!(snapshot.uri.query(), Some("grant_type=authorization_code"));
    let authorization = snapshot
        .headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok());
    assert_eq!(authorization, Some("Bearer sk-probe"));
    assert_eq!(snapshot.client_ip.as_deref(), Some("203.0.113.7"));
}
