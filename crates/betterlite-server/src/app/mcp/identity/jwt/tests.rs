#![cfg(test)]

use super::Jwt;
use crate::app::mcp::identity::Gateway;
use betterlite_config::sections::auth_backend_dispatch::AuthSwitch;
use betterlite_server_mcp::mcp::credential_write::JwtAdmission as _;
use rstest::rstest;

#[rstest]
#[case::configured([true, true, true], true)]
#[case::no_database([true, true, false], false)]
#[case::no_premium([true, false, true], false)]
#[case::disabled([false, true, true], false)]
fn enabled_requires_every_gate(#[case] gates: [bool; 3], #[case] expected: bool) {
    let [configured, premium, database] = gates;
    let jwt = Jwt {
        gateway: Gateway::default(),
        configured: AuthSwitch(configured),
        premium,
        database,
        mapping: AuthSwitch(true),
    };
    assert_eq!(jwt.enabled(), expected);
    assert!(jwt.mapping_configured());
}

use crate::app::mcp::state::McpState;
use crate::routes::tests::{empty_config, state_for};
use betterlite_server_mcp::mcp::credential_write::AuthRequest;
use http::{HeaderMap, Method};
use secrecy::SecretString;

#[tokio::test]
async fn disabled() {
    let state = state_for(&empty_config());
    let mcp = McpState::shared(&state);
    let jwt = &mcp.identity.callers.as_ref().unwrap().bridge.jwt;
    let token = SecretString::from("unknown");
    let request = AuthRequest {
        headers: &HeaderMap::new(),
        method: &Method::POST,
        write_route: Some("/mcp/credentials"),
    };
    assert_eq!(
        jwt.map_to_key(&token).await.unwrap_err().to_string(),
        "JWT authentication disabled"
    );
    jwt.resolve_identity(&token).await.unwrap_err();
    jwt.authorize(&token, request).await.unwrap_err();
}

use betterlite_auth::auth_errors::conversion::AuthFailure;

#[test]
fn validation_category() {
    let failure = AuthFailure::Http {
        detail: "private token detail".to_owned(),
        param: None,
        status_code: 403,
        invalid_virtual_key: false,
    };
    assert_eq!(super::validation(&failure).to_string(), "auth_error (403)");
}

#[test]
fn required_port() {
    assert_eq!(super::required(Some("jwt"), "verification").unwrap(), "jwt");
    let missing = super::required(None::<&str>, "verification").unwrap_err();
    assert_eq!(missing.to_string(), "JWT verification unavailable");
}
