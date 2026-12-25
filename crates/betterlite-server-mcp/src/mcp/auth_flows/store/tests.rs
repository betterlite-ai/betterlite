#![cfg(test)]

use betterlite_mcp::credential_contracts::token_endpoint_auth::TokenEndpointClientAuth;
use betterlite_mcp::oauth_state::sealed::BridgeAuthorizationCode;
use betterlite_mcp::server_record::MCPServer;
use secrecy::ExposeSecret;

use super::{store_user_token, stored_token_fields};
use crate::mcp::auth_flows::exchange::json::UpstreamToken;
use crate::mcp::auth_flows::tests::testing::{
    FakeTokens, World, empty_client_auth, flow_server, token_args,
};
use crate::mcp::auth_flows::{GrantContext, PreparedGrant};
use crate::mcp::dcr_flows::tests::testing::{PROXY_BASE, SERVER, request, store_failure};
use crate::mcp::oauth_routes::ports::TokenArgs;
use betterlite_mcp::oauth_state::token_rules::response::TokenFields;

fn body(raw: &str) -> UpstreamToken {
    UpstreamToken::parse(raw).expect("the body is JSON")
}

fn fields(raw: &str) -> TokenFields {
    body(raw).parsed.fields.expect("the body is a JSON object")
}

fn store_context<'flow>(
    server: &'flow MCPServer,
    args: &'flow TokenArgs<'flow>,
    token_request: &'flow TokenEndpointClientAuth,
) -> GrantContext<'flow> {
    GrantContext {
        server,
        args,
        token_request,
        request_base_url: PROXY_BASE,
        request_user_id: None,
    }
}

fn plain_grant() -> PreparedGrant {
    PreparedGrant {
        token_data: Vec::new(),
        refresh_ownership: None,
        bridge_identity: None,
        mint_ready: None,
        refresh_scope: None,
        is_bridge: false,
    }
}

fn sealed_grant(user: &str) -> PreparedGrant {
    PreparedGrant {
        bridge_identity: Some(BridgeAuthorizationCode {
            litellm_user_id: user.to_owned(),
            mcp_server_id: SERVER.to_owned(),
            oauth_nonce: Some("nonce-1".to_owned()),
            upstream_code: "upstream-code".to_owned(),
        }),
        ..plain_grant()
    }
}

fn secret_text(secret: Option<&secrecy::SecretString>) -> Option<&str> {
    secret.map(ExposeSecret::expose_secret)
}

#[test]
fn fields_require_a_non_empty_access_token() {
    let token_fields = fields(r#"{"access_token":"a"}"#);
    let token = stored_token_fields(&token_fields).expect("a text access token is usable");
    assert_eq!(token.access_token.expose_secret(), "a");
    assert_eq!(secret_text(token.refresh_token), None);
    assert_eq!(token.expires_in, None);
    assert_eq!(token.scopes, None);
    let empty = fields("{}");
    assert!(stored_token_fields(&empty).is_none());
    let blank = fields(r#"{"access_token":""}"#);
    assert!(stored_token_fields(&blank).is_none());
    let number = fields(r#"{"access_token":42}"#);
    assert!(stored_token_fields(&number).is_none());
}

#[test]
fn fields_keep_the_optional_values() {
    let token_fields = fields(
        r#"{"access_token":"a","refresh_token":"r","expires_in":3600,"scope":"read write"}"#,
    );
    let token = stored_token_fields(&token_fields).expect("the access token is usable");
    assert_eq!(secret_text(token.refresh_token), Some("r"));
    assert_eq!(token.expires_in, Some(3600));
    assert_eq!(
        token.scopes,
        Some(vec!["read".to_owned(), "write".to_owned()])
    );
}

#[test]
fn empty_optional_fields_are_dropped() {
    let token_fields = fields(r#"{"access_token":"a","refresh_token":"","scope":""}"#);
    let token = stored_token_fields(&token_fields).expect("the access token is usable");
    assert_eq!(secret_text(token.refresh_token), None);
    assert_eq!(token.scopes, None);
}

#[test]
fn expires_in_accepts_a_numeric_text() {
    let text_body = fields(r#"{"access_token":"a","expires_in":" 120 "}"#);
    let text = stored_token_fields(&text_body).expect("the access token is usable");
    assert_eq!(text.expires_in, Some(120));
    let float_body = fields(r#"{"access_token":"a","expires_in":1.5}"#);
    let float = stored_token_fields(&float_body).expect("the access token is usable");
    assert_eq!(float.expires_in, None);
    let words_body = fields(r#"{"access_token":"a","expires_in":"soon"}"#);
    let words = stored_token_fields(&words_body).expect("the access token is usable");
    assert_eq!(words.expires_in, None);
}

#[test]
fn the_scope_splits_on_whitespace() {
    let token_fields = fields(r#"{"access_token":"a","scope":"read  write\tadmin"}"#);
    let token = stored_token_fields(&token_fields).expect("the access token is usable");
    assert_eq!(
        token.scopes,
        Some(vec![
            "read".to_owned(),
            "write".to_owned(),
            "admin".to_owned()
        ])
    );
}

#[tokio::test]
async fn a_body_without_an_access_token_is_not_stored() {
    let server = flow_server("");
    let tokens = FakeTokens::default();
    let response = body("{}");
    store_user_token(
        &tokens,
        &server,
        "user-1",
        response.parsed.fields.as_ref(),
        None,
    )
    .await;
    assert!(tokens.recorded_stores().is_empty());
    assert!(tokens.recorded_warms().is_empty());
}

#[tokio::test]
async fn a_stored_token_warms_the_cache() {
    let server = flow_server("");
    let tokens = FakeTokens::default();
    let response = body(r#"{"access_token":"a","expires_in":3600}"#);
    store_user_token(
        &tokens,
        &server,
        "user-1",
        response.parsed.fields.as_ref(),
        Some("proof"),
    )
    .await;
    let stores = tokens.recorded_stores();
    assert_eq!(stores.len(), 1);
    assert_eq!(stores[0].user_id, "user-1");
    assert_eq!(stores[0].access_token, "a");
    assert_eq!(stores[0].expires_in, Some(3600));
    assert_eq!(stores[0].proof.as_deref(), Some("proof"));
    let warms = tokens.recorded_warms();
    assert_eq!(warms.len(), 1);
    assert_eq!(warms[0].access_token, "a");
    assert_eq!(warms[0].expires_in, Some(3600));
    assert_eq!(warms[0].proof.as_deref(), Some("proof"));
}

#[tokio::test]
async fn a_store_failure_skips_the_warm() {
    let server = flow_server("");
    let tokens = FakeTokens::store_failing(store_failure("db down"));
    let response = body(r#"{"access_token":"a"}"#);
    store_user_token(
        &tokens,
        &server,
        "user-1",
        response.parsed.fields.as_ref(),
        None,
    )
    .await;
    assert_eq!(tokens.recorded_stores().len(), 1);
    assert!(tokens.recorded_warms().is_empty());
}

#[tokio::test]
async fn a_warm_failure_is_swallowed() {
    let server = flow_server("");
    let tokens = FakeTokens::warm_failing(store_failure("cache down"));
    let response = body(r#"{"access_token":"a"}"#);
    store_user_token(
        &tokens,
        &server,
        "user-1",
        response.parsed.fields.as_ref(),
        None,
    )
    .await;
    assert_eq!(tokens.recorded_stores().len(), 1);
    assert_eq!(tokens.recorded_warms().len(), 1);
}

#[tokio::test]
async fn the_sealed_user_stores_by_its_own_identity() {
    let plain = flow_server("");
    let request = request();
    let args = token_args(&request, &plain);
    let token_request = empty_client_auth();
    let context = store_context(&plain, &args, &token_request);
    let mut world = World::default();
    world.users.can_store = true;
    let response = body(r#"{"access_token":"a"}"#);
    world
        .flows()
        .store_per_user_token(&context, &sealed_grant("user-1"), &response, None)
        .await;
    let stores = world.tokens.recorded_stores();
    assert_eq!(stores.len(), 1);
    assert_eq!(stores[0].user_id, "user-1");
    assert_eq!(
        world.users.calls.entries(),
        vec![format!("can_store Some(\"user-1\") {SERVER}")]
    );
}

#[tokio::test]
async fn a_denied_sealed_user_does_not_store() {
    let plain = flow_server("");
    let request = request();
    let args = token_args(&request, &plain);
    let token_request = empty_client_auth();
    let context = store_context(&plain, &args, &token_request);
    let world = World::default();
    let response = body(r#"{"access_token":"a"}"#);
    world
        .flows()
        .store_per_user_token(&context, &sealed_grant("user-1"), &response, None)
        .await;
    assert!(world.tokens.recorded_stores().is_empty());
    assert_eq!(
        world.users.calls.entries(),
        vec![format!("can_store Some(\"user-1\") {SERVER}")]
    );
}

#[tokio::test]
async fn the_request_user_stores_when_it_owns_the_credential() {
    let plain = flow_server("");
    let request = request();
    let args = token_args(&request, &plain);
    let token_request = empty_client_auth();
    let mut context = store_context(&plain, &args, &token_request);
    context.request_user_id = Some("user-1");
    let mut world = World::default();
    world.users.credential_user = Some("user-1".to_owned());
    let response = body(r#"{"access_token":"a"}"#);
    world
        .flows()
        .store_per_user_token(&context, &plain_grant(), &response, None)
        .await;
    let stores = world.tokens.recorded_stores();
    assert_eq!(stores.len(), 1);
    assert_eq!(stores[0].user_id, "user-1");
}

#[tokio::test]
async fn a_different_credential_owner_does_not_store() {
    let plain = flow_server("");
    let request = request();
    let args = token_args(&request, &plain);
    let token_request = empty_client_auth();
    let mut context = store_context(&plain, &args, &token_request);
    context.request_user_id = Some("user-1");
    let mut world = World::default();
    world.users.credential_user = Some("user-2".to_owned());
    let response = body(r#"{"access_token":"a"}"#);
    world
        .flows()
        .store_per_user_token(&context, &plain_grant(), &response, None)
        .await;
    assert!(world.tokens.recorded_stores().is_empty());
    assert_eq!(
        world.users.calls.entries(),
        vec![format!("credential_user {SERVER}")]
    );
}

#[tokio::test]
async fn no_user_skips_the_store() {
    let plain = flow_server("");
    let request = request();
    let args = token_args(&request, &plain);
    let token_request = empty_client_auth();
    let context = store_context(&plain, &args, &token_request);
    let world = World::default();
    let response = body(r#"{"access_token":"a"}"#);
    world
        .flows()
        .store_per_user_token(&context, &plain_grant(), &response, None)
        .await;
    assert!(world.tokens.recorded_stores().is_empty());
    assert!(world.users.calls.entries().is_empty());
}

#[tokio::test]
async fn an_empty_request_user_is_ignored() {
    let plain = flow_server("");
    let request = request();
    let args = token_args(&request, &plain);
    let token_request = empty_client_auth();
    let mut context = store_context(&plain, &args, &token_request);
    context.request_user_id = Some("");
    let world = World::default();
    let response = body(r#"{"access_token":"a"}"#);
    world
        .flows()
        .store_per_user_token(&context, &plain_grant(), &response, None)
        .await;
    assert!(world.tokens.recorded_stores().is_empty());
    assert!(world.users.calls.entries().is_empty());
}
