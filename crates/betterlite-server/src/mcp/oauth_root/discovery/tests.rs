#![cfg(test)]

use std::sync::Arc;

use axum::http::StatusCode;

use crate::mcp::dcr_flows::tests::testing::{SERVER, oauth_server, server_named};
use crate::mcp::oauth_root::AUTHORIZATION_SERVER_PATH;
use crate::mcp::oauth_root::tests::support::{
    FakeAuth, FakeFlows, call, fixture, get, no_signer, proxied, root, signing,
    trusted_proxy_settings,
};

const NAMED: &str = r#"{"issuer":"https://proxy.example.test/test-oauth-1","authorization_endpoint":"https://proxy.example.test/test-oauth-1/authorize","token_endpoint":"https://proxy.example.test/test-oauth-1/token","response_types_supported":["code"],"scopes_supported":[],"grant_types_supported":["authorization_code","refresh_token"],"code_challenge_methods_supported":["S256"],"token_endpoint_auth_methods_supported":["client_secret_post"],"registration_endpoint":"https://proxy.example.test/test-oauth-1/register"}"#;

const SCOPED: &str = r#"{"issuer":"https://proxy.example.test/test-oauth-1","authorization_endpoint":"https://proxy.example.test/test-oauth-1/authorize","token_endpoint":"https://proxy.example.test/test-oauth-1/token","response_types_supported":["code"],"scopes_supported":["files:read","files:write"],"grant_types_supported":["authorization_code","refresh_token"],"code_challenge_methods_supported":["S256"],"token_endpoint_auth_methods_supported":["client_secret_post"],"registration_endpoint":"https://proxy.example.test/test-oauth-1/register"}"#;

const STANDARD: &str = r#"{"issuer":"https://proxy.example.test/mcp/test-oauth-1","authorization_endpoint":"https://proxy.example.test/test-oauth-1/authorize","token_endpoint":"https://proxy.example.test/test-oauth-1/token","response_types_supported":["code"],"scopes_supported":[],"grant_types_supported":["authorization_code","refresh_token"],"code_challenge_methods_supported":["S256"],"token_endpoint_auth_methods_supported":["client_secret_post"],"registration_endpoint":"https://proxy.example.test/test-oauth-1/register"}"#;

const LEGACY: &str = r#"{"issuer":"https://proxy.example.test/test-oauth-1/mcp","authorization_endpoint":"https://proxy.example.test/test-oauth-1/authorize","token_endpoint":"https://proxy.example.test/test-oauth-1/token","response_types_supported":["code"],"scopes_supported":[],"grant_types_supported":["authorization_code","refresh_token"],"code_challenge_methods_supported":["S256"],"token_endpoint_auth_methods_supported":["client_secret_post"],"registration_endpoint":"https://proxy.example.test/test-oauth-1/register"}"#;

const BARE: &str = r#"{"issuer":"https://proxy.example.test","authorization_endpoint":"https://proxy.example.test/authorize","token_endpoint":"https://proxy.example.test/token","response_types_supported":["code"],"scopes_supported":[],"grant_types_supported":["authorization_code","refresh_token"],"code_challenge_methods_supported":["S256"],"token_endpoint_auth_methods_supported":["client_secret_post"],"registration_endpoint":"https://proxy.example.test/register"}"#;

const OPENID_NAMED: &str = r#"{"issuer":"https://proxy.example.test","authorization_endpoint":"https://proxy.example.test/test-oauth-1/authorize","token_endpoint":"https://proxy.example.test/test-oauth-1/token","response_types_supported":["code"],"scopes_supported":[],"grant_types_supported":["authorization_code","refresh_token"],"code_challenge_methods_supported":["S256"],"token_endpoint_auth_methods_supported":["client_secret_post"],"registration_endpoint":"https://proxy.example.test/test-oauth-1/register"}"#;

const OPENID_SCOPED: &str = r#"{"issuer":"https://proxy.example.test","authorization_endpoint":"https://proxy.example.test/test-oauth-1/authorize","token_endpoint":"https://proxy.example.test/test-oauth-1/token","response_types_supported":["code"],"scopes_supported":["s1"],"grant_types_supported":["authorization_code","refresh_token"],"code_challenge_methods_supported":["S256"],"token_endpoint_auth_methods_supported":["client_secret_post"],"registration_endpoint":"https://proxy.example.test/test-oauth-1/register"}"#;

const OPENID_JWKS: &str = r#"{"issuer":"https://proxy.example.test","authorization_endpoint":"https://proxy.example.test/test-oauth-1/authorize","token_endpoint":"https://proxy.example.test/test-oauth-1/token","response_types_supported":["code"],"scopes_supported":[],"grant_types_supported":["authorization_code","refresh_token"],"code_challenge_methods_supported":["S256"],"token_endpoint_auth_methods_supported":["client_secret_post"],"registration_endpoint":"https://proxy.example.test/test-oauth-1/register","jwks_uri":"https://proxy.example.test/.well-known/jwks.json","id_token_signing_alg_values_supported":["RS256"]}"#;

const OPENID_DISPLAY: &str = r#"{"issuer":"https://proxy.example.test","authorization_endpoint":"https://proxy.example.test/display-name/authorize","token_endpoint":"https://proxy.example.test/display-name/token","response_types_supported":["code"],"scopes_supported":[],"grant_types_supported":["authorization_code","refresh_token"],"code_challenge_methods_supported":["S256"],"token_endpoint_auth_methods_supported":["client_secret_post"],"registration_endpoint":"https://proxy.example.test/display-name/register"}"#;

fn named_path(suffix: &str) -> String {
    format!("{AUTHORIZATION_SERVER_PATH}{suffix}")
}

#[tokio::test]
async fn the_named_document_has_litellm_keys_in_order() {
    let app = fixture(vec![oauth_server("")], no_signer());
    let reply = call(&app.router, get(&named_path(&format!("/{SERVER}")))).await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(reply.header("content-type"), Some("application/json"));
    assert_eq!(reply.body, NAMED);
}

#[tokio::test]
async fn the_standard_path_puts_the_mcp_prefix_in_the_issuer() {
    let app = fixture(vec![oauth_server("")], no_signer());
    let reply = call(&app.router, get(&named_path(&format!("/mcp/{SERVER}")))).await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(reply.body, STANDARD);
}

#[tokio::test]
async fn the_legacy_path_puts_mcp_after_the_name_in_the_issuer() {
    let app = fixture(vec![oauth_server("")], no_signer());
    let reply = call(&app.router, get(&named_path(&format!("/{SERVER}/mcp")))).await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(reply.body, LEGACY);
}

#[tokio::test]
async fn the_server_scopes_fill_scopes_supported() {
    let app = fixture(
        vec![oauth_server(r#","scopes":["files:read","files:write"]"#)],
        no_signer(),
    );
    let reply = call(&app.router, get(&named_path(&format!("/{SERVER}")))).await;
    assert_eq!(reply.body, SCOPED);
}

#[tokio::test]
async fn an_empty_scope_list_stays_empty() {
    let app = fixture(vec![oauth_server(r#","scopes":[]"#)], no_signer());
    let reply = call(&app.router, get(&named_path(&format!("/{SERVER}")))).await;
    assert_eq!(reply.body, NAMED);
}

#[tokio::test]
async fn a_trailing_slash_is_not_a_discovery_route() {
    let app = fixture(vec![oauth_server("")], no_signer());
    let reply = call(&app.router, get(&named_path(&format!("/{SERVER}/")))).await;
    assert_eq!(reply.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn an_unknown_server_is_a_404_with_litellms_detail() {
    let app = fixture(vec![oauth_server("")], no_signer());
    let reply = call(&app.router, get(&named_path("/missing"))).await;
    assert_eq!(reply.status, StatusCode::NOT_FOUND);
    assert_eq!(
        reply.body,
        r#"{"detail":"MCP server 'missing' is not an OAuth authorization server"}"#
    );
}

#[tokio::test]
async fn a_non_oauth_server_is_the_same_404() {
    let app = fixture(
        vec![server_named(
            SERVER,
            SERVER,
            r#","auth_type":"bearer_token""#,
        )],
        no_signer(),
    );
    let reply = call(&app.router, get(&named_path(&format!("/{SERVER}")))).await;
    assert_eq!(reply.status, StatusCode::NOT_FOUND);
    assert_eq!(
        reply.body,
        r#"{"detail":"MCP server 'test-oauth-1' is not an OAuth authorization server"}"#
    );
}

#[tokio::test]
async fn a_dcr_bridge_serves_the_document() {
    let app = fixture(
        vec![server_named(
            SERVER,
            SERVER,
            r#","auth_type":"true_passthrough","dcr_bridge":true"#,
        )],
        no_signer(),
    );
    let reply = call(&app.router, get(&named_path(&format!("/{SERVER}")))).await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(reply.body, NAMED);
}

#[tokio::test]
async fn openid_configuration_without_a_signer_omits_the_jwks_fields() {
    let app = fixture(vec![oauth_server("")], no_signer());
    let reply = call(&app.router, get("/.well-known/openid-configuration")).await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(reply.body, OPENID_NAMED);
}

#[tokio::test]
async fn openid_configuration_takes_scopes_from_the_single_oauth2_server() {
    let app = fixture(vec![oauth_server(r#","scopes":["s1"]"#)], no_signer());
    let reply = call(&app.router, get("/.well-known/openid-configuration")).await;
    assert_eq!(reply.body, OPENID_SCOPED);
}

#[tokio::test]
async fn openid_configuration_with_a_signer_appends_the_jwks_fields() {
    let app = fixture(vec![oauth_server("")], signing());
    let reply = call(&app.router, get("/.well-known/openid-configuration")).await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(reply.body, OPENID_JWKS);
}

#[tokio::test]
async fn openid_configuration_uses_the_servers_display_name() {
    let app = fixture(
        vec![oauth_server(r#","server_name":"display-name""#)],
        no_signer(),
    );
    let reply = call(&app.router, get("/.well-known/openid-configuration")).await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(reply.body, OPENID_DISPLAY);
}

#[tokio::test]
async fn an_empty_display_name_falls_back_to_the_record_name() {
    let app = fixture(vec![oauth_server(r#","server_name":"""#)], no_signer());
    let reply = call(&app.router, get("/.well-known/openid-configuration")).await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(reply.body, OPENID_NAMED);
}

#[tokio::test]
async fn openid_configuration_with_two_oauth_servers_stays_bare() {
    let app = fixture(
        vec![
            oauth_server(""),
            server_named("oauth-2", "oauth-2", r#","auth_type":"oauth2""#),
        ],
        no_signer(),
    );
    let reply = call(&app.router, get("/.well-known/openid-configuration")).await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(reply.body, BARE);
}

#[tokio::test]
async fn an_external_caller_behind_a_trusted_proxy_cannot_see_a_private_server() {
    let servers = vec![server_named(
        SERVER,
        SERVER,
        r#","auth_type":"oauth2","available_on_public_internet":false"#,
    )];
    let mut oauth_root = root(FakeFlows::new(), no_signer(), FakeAuth::allowing(), servers);
    oauth_root.trusted_network = Arc::new(trusted_proxy_settings());
    let app = oauth_root.router();
    let path = named_path(&format!("/{SERVER}"));
    let outside = call(&app, proxied(get(&path), "203.0.113.9")).await;
    assert_eq!(outside.status, StatusCode::NOT_FOUND);
    assert_eq!(
        outside.body,
        r#"{"detail":"MCP server 'test-oauth-1' is not an OAuth authorization server"}"#
    );
    let inside = call(&app, proxied(get(&path), "10.9.8.7")).await;
    assert_eq!(inside.status, StatusCode::OK);
    assert_eq!(inside.body, NAMED);
}
