#![cfg(test)]

use axum::http::StatusCode;

use crate::mcp::oauth_root::jwks_route::JWKS_PATH;
use crate::mcp::oauth_root::tests::support::{
    call, fixture, get, no_signer, signing, signing_with,
};

const EMPTY: &str = r#"{"keys":[]}"#;

const KEYS: &str =
    r#"{"keys":[{"kty":"RSA","alg":"RS256","use":"sig","kid":"kid-1","n":"modulus","e":"AQAB"}]}"#;

#[tokio::test]
async fn a_server_without_a_signer_serves_an_empty_key_set_for_a_minute() {
    let app = fixture(vec![], no_signer());
    let reply = call(&app.router, get(JWKS_PATH)).await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(reply.header("content-type"), Some("application/json"));
    assert_eq!(reply.header("cache-control"), Some("public, max-age=60"));
    assert_eq!(reply.body, EMPTY);
}

#[tokio::test]
async fn the_key_set_carries_the_signer_keys() {
    let app = fixture(vec![], signing());
    let reply = call(&app.router, get(JWKS_PATH)).await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(reply.body, KEYS);
    assert_eq!(reply.header("cache-control"), Some("public, max-age=3600"));
}

#[tokio::test]
async fn the_cache_lifetime_comes_from_the_signer() {
    let app = fixture(vec![], signing_with(300));
    let reply = call(&app.router, get(JWKS_PATH)).await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(reply.header("cache-control"), Some("public, max-age=300"));
}
