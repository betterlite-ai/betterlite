#![cfg(test)]

use axum::http::StatusCode;
use betterlite_mcp::credential_contracts::token_endpoint_auth::TokenEndpointClientAuth;
use betterlite_mcp::gateway_dcr::oauth_error::OauthErrorCode;
use betterlite_mcp::oauth_state::sealed::seal_bridge_code;
use betterlite_mcp::server_record::MCPServer;
use betterlite_models::decisions::Json;

use crate::mcp::auth_flows::tests::testing::{
    FakeBridge, World, bridge_callback_server, delegate_server, empty_client_auth, enforced,
    exposed, field, flow_server, header_value, json_body, oauth_error, relay_server, token_args,
};
use crate::mcp::auth_flows::{GrantContext, GrantPrep};
use crate::mcp::dcr_flows::tests::testing::{PROXY_BASE, SERVER, request};
use crate::mcp::oauth_routes::ports::{RequestParts, TokenArgs};

fn code_context<'flow>(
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

fn sealed_code(world: &World, server_id: &str, user: &str, nonce: Option<&str>) -> String {
    seal_bridge_code("upstream-code", user, server_id, nonce, &world.cipher)
}

#[tokio::test]
async fn a_plain_code_uses_the_gateway_callback() {
    let server = flow_server("");
    let request = request();
    let args = token_args(&request, &server);
    let token_request = empty_client_auth();
    let context = code_context(&server, &args, &token_request);
    let world = World::default();
    let flows = world.flows();
    let GrantPrep::Ready(grant) = flows
        .prepare_code_grant(&context)
        .await
        .expect("a plain code prepares")
    else {
        panic!("a plain code is not answered early");
    };
    assert_eq!(
        exposed(&grant.token_data),
        vec![
            ("grant_type".to_owned(), "authorization_code".to_owned()),
            ("code".to_owned(), "raw-code".to_owned()),
            ("redirect_uri".to_owned(), format!("{PROXY_BASE}/callback")),
        ]
    );
    assert!(!grant.is_bridge);
    assert!(grant.mint_ready.is_none());
    assert!(grant.bridge_identity.is_none());
    assert!(world.bridge.calls.entries().is_empty());
}

#[tokio::test]
async fn a_missing_code_is_a_bad_request() {
    let server = flow_server("");
    let request = request();
    let mut args = token_args(&request, &server);
    args.code = None;
    let token_request = empty_client_auth();
    let context = code_context(&server, &args, &token_request);
    let world = World::default();
    let flows = world.flows();
    let error = flows
        .prepare_code_grant(&context)
        .await
        .expect_err("a code grant without its code is refused");
    assert_eq!(error.status, StatusCode::BAD_REQUEST);
    assert_eq!(
        error.detail,
        Json::Text("code is required for authorization_code grant".to_owned())
    );
}

#[tokio::test]
async fn an_empty_code_is_a_bad_request() {
    let server = flow_server("");
    let request = request();
    let mut args = token_args(&request, &server);
    args.code = Some("");
    let token_request = empty_client_auth();
    let context = code_context(&server, &args, &token_request);
    let world = World::default();
    let flows = world.flows();
    let error = flows
        .prepare_code_grant(&context)
        .await
        .expect_err("an empty code is no code");
    assert_eq!(error.status, StatusCode::BAD_REQUEST);
    assert_eq!(
        error.detail,
        Json::Text("code is required for authorization_code grant".to_owned())
    );
}

#[tokio::test]
async fn a_sealed_code_for_another_server_is_refused() {
    let server = flow_server("");
    let request = request();
    let world = World::default();
    let other = sealed_code(&world, "other-server", "user-1", None);
    let mut args = token_args(&request, &server);
    args.code = Some(&other);
    let token_request = empty_client_auth();
    let context = code_context(&server, &args, &token_request);
    let flows = world.flows();
    let error = flows
        .prepare_code_grant(&context)
        .await
        .expect_err("a code sealed for another server is refused");
    assert_eq!(error.status, StatusCode::BAD_REQUEST);
    assert_eq!(
        error.detail,
        Json::Text("Authorization code was issued for a different MCP server".to_owned())
    );
}

#[tokio::test]
async fn a_sealed_code_opens_to_its_upstream_code() {
    let server = flow_server("");
    let request = request();
    let world = World::default();
    let sealed = sealed_code(&world, SERVER, "user-1", Some("nonce-1"));
    let mut args = token_args(&request, &server);
    args.code = Some(&sealed);
    let token_request = empty_client_auth();
    let context = code_context(&server, &args, &token_request);
    let flows = world.flows();
    let GrantPrep::Ready(grant) = flows
        .prepare_code_grant(&context)
        .await
        .expect("a sealed code prepares")
    else {
        panic!("a sealed code is not answered early");
    };
    assert_eq!(
        exposed(&grant.token_data).get(1),
        Some(&("code".to_owned(), "upstream-code".to_owned()))
    );
    let identity = grant
        .bridge_identity
        .as_ref()
        .expect("the sealed identity is kept");
    assert_eq!(identity.litellm_user_id, "user-1");
    assert_eq!(identity.upstream_code, "upstream-code");
    assert!(!grant.is_bridge);
}

#[tokio::test]
async fn an_empty_verifier_is_not_sent() {
    let server = flow_server("");
    let request = request();
    let mut args = token_args(&request, &server);
    args.code_verifier = Some("");
    let token_request = empty_client_auth();
    let context = code_context(&server, &args, &token_request);
    let world = World::default();
    let flows = world.flows();
    let GrantPrep::Ready(grant) = flows
        .prepare_code_grant(&context)
        .await
        .expect("a plain code prepares")
    else {
        panic!("a plain code is not answered early");
    };
    assert_eq!(grant.token_data.len(), 3);
}

#[tokio::test]
async fn the_given_verifier_joins_the_form() {
    let server = flow_server("");
    let request = request();
    let mut args = token_args(&request, &server);
    args.code_verifier = Some("verifier");
    let token_request = empty_client_auth();
    let context = code_context(&server, &args, &token_request);
    let world = World::default();
    let flows = world.flows();
    let GrantPrep::Ready(grant) = flows
        .prepare_code_grant(&context)
        .await
        .expect("a plain code prepares")
    else {
        panic!("a plain code is not answered early");
    };
    assert_eq!(
        exposed(&grant.token_data).last(),
        Some(&("code_verifier".to_owned(), "verifier".to_owned()))
    );
}

#[tokio::test]
async fn a_plain_code_under_enforce_binding_is_forbidden() {
    let server = enforced(flow_server(""));
    let request = request();
    let args = token_args(&request, &server);
    let token_request = empty_client_auth();
    let context = code_context(&server, &args, &token_request);
    let world = World::default();
    let flows = world.flows();
    let error = flows
        .prepare_code_grant(&context)
        .await
        .expect_err("an enforced server never accepts a plain code");
    assert_eq!(error.status, StatusCode::FORBIDDEN);
    assert_eq!(
        field(&error.detail, "error"),
        Json::Text("oauth_identity_binding_failed".to_owned())
    );
}

#[tokio::test]
async fn an_identity_without_a_nonce_is_forbidden() {
    let server = enforced(flow_server(""));
    let request = request();
    let world = World::default();
    let sealed = sealed_code(&world, SERVER, "user-1", None);
    let mut args = token_args(&request, &server);
    args.code = Some(&sealed);
    args.code_verifier = Some("verifier");
    let token_request = empty_client_auth();
    let context = code_context(&server, &args, &token_request);
    let flows = world.flows();
    let error = flows
        .prepare_code_grant(&context)
        .await
        .expect_err("an identity without a nonce is refused");
    assert_eq!(error.status, StatusCode::FORBIDDEN);
    assert_eq!(
        field(&error.detail, "error"),
        Json::Text("oauth_identity_binding_failed".to_owned())
    );
}

#[tokio::test]
async fn another_users_identity_is_a_principal_mismatch() {
    let server = enforced(flow_server(""));
    let request = request();
    let world = World::default();
    let sealed = sealed_code(&world, SERVER, "user-1", Some("nonce-1"));
    let mut args = token_args(&request, &server);
    args.code = Some(&sealed);
    let token_request = empty_client_auth();
    let mut context = code_context(&server, &args, &token_request);
    context.request_user_id = Some("user-9");
    let flows = world.flows();
    let error = flows
        .prepare_code_grant(&context)
        .await
        .expect_err("the presented user must own the sealed identity");
    assert_eq!(error.status, StatusCode::FORBIDDEN);
    assert_eq!(
        field(&error.detail, "error"),
        Json::Text("oauth_principal_mismatch".to_owned())
    );
}

#[tokio::test]
async fn a_missing_verifier_under_enforce_binding_is_forbidden() {
    let server = enforced(flow_server(""));
    let request = request();
    let world = World::default();
    let sealed = sealed_code(&world, SERVER, "user-1", Some("nonce-1"));
    let mut args = token_args(&request, &server);
    args.code = Some(&sealed);
    let token_request = empty_client_auth();
    let mut context = code_context(&server, &args, &token_request);
    context.request_user_id = Some("user-1");
    let flows = world.flows();
    let error = flows
        .prepare_code_grant(&context)
        .await
        .expect_err("the binding needs the verifier");
    assert_eq!(error.status, StatusCode::FORBIDDEN);
    assert_eq!(
        field(&error.detail, "error"),
        Json::Text("oauth_identity_binding_failed".to_owned())
    );
}

#[tokio::test]
async fn an_enforced_sealed_code_passes_the_binding() {
    let server = enforced(flow_server(""));
    let request = request();
    let world = World::default();
    let sealed = sealed_code(&world, SERVER, "user-1", Some("nonce-1"));
    let mut args = token_args(&request, &server);
    args.code = Some(&sealed);
    args.code_verifier = Some("verifier");
    let token_request = empty_client_auth();
    let mut context = code_context(&server, &args, &token_request);
    context.request_user_id = Some("user-1");
    let flows = world.flows();
    let GrantPrep::Ready(grant) = flows
        .prepare_code_grant(&context)
        .await
        .expect("matching identity, nonce and verifier prepare")
    else {
        panic!("an enforced sealed code is not answered early");
    };
    assert_eq!(
        exposed(&grant.token_data).last(),
        Some(&("code_verifier".to_owned(), "verifier".to_owned()))
    );
    let identity = grant
        .bridge_identity
        .as_ref()
        .expect("the identity is kept");
    assert_eq!(identity.oauth_nonce.as_deref(), Some("nonce-1"));
}

#[tokio::test]
async fn a_relay_keeps_the_client_redirect_uri() {
    let server = relay_server();
    let request = request();
    let client_callback = "https://client.example.test/cb";
    let mut args = token_args(&request, &server);
    args.redirect_uri = Some(client_callback);
    let token_request = empty_client_auth();
    let context = code_context(&server, &args, &token_request);
    let world = World::default();
    let flows = world.flows();
    let GrantPrep::Ready(grant) = flows
        .prepare_code_grant(&context)
        .await
        .expect("a relay code prepares")
    else {
        panic!("a relay code is not answered early");
    };
    assert_eq!(
        exposed(&grant.token_data).get(2),
        Some(&("redirect_uri".to_owned(), client_callback.to_owned()))
    );
    assert!(grant.is_bridge);
    assert!(grant.mint_ready.is_some());
}

#[tokio::test]
async fn a_relay_without_a_redirect_uri_is_a_bad_request() {
    let server = relay_server();
    let request = request();
    let args = token_args(&request, &server);
    let token_request = empty_client_auth();
    let context = code_context(&server, &args, &token_request);
    let world = World::default();
    let flows = world.flows();
    let error = flows
        .prepare_code_grant(&context)
        .await
        .expect_err("a relay needs the client redirect_uri");
    assert_eq!(error.status, StatusCode::BAD_REQUEST);
    assert_eq!(
        error.detail,
        Json::Text(
            "redirect_uri is required for the authorization_code grant on this server; send the same redirect_uri used on the authorization request"
                .to_owned()
        )
    );
}

#[tokio::test]
async fn the_bridge_mint_is_armed_before_the_upstream() {
    let server = bridge_callback_server();
    let request = request();
    let world = World::default();
    let sealed = sealed_code(&world, SERVER, "user-1", Some("nonce-1"));
    let mut args = token_args(&request, &server);
    args.code = Some(&sealed);
    args.code_verifier = Some("verifier");
    let token_request = empty_client_auth();
    let context = code_context(&server, &args, &token_request);
    let flows = world.flows();
    let GrantPrep::Ready(grant) = flows
        .prepare_code_grant(&context)
        .await
        .expect("a bridge code prepares")
    else {
        panic!("a bridge code is not answered early");
    };
    assert!(grant.is_bridge);
    let ready = grant.mint_ready.as_ref().expect("the mint is armed");
    assert_eq!(ready.identity.subject, "user-1");
    assert_eq!(
        world.bridge.calls.entries(),
        vec!["prepare_mint test-oauth-1".to_owned()]
    );
}

#[tokio::test]
async fn a_bridge_mint_refusal_answers_the_client() {
    let server = bridge_callback_server();
    let request = request();
    let mut world = World::default();
    let sealed = sealed_code(&world, SERVER, "user-1", Some("nonce-1"));
    let mut args = token_args(&request, &server);
    args.code = Some(&sealed);
    let token_request = empty_client_auth();
    let context = code_context(&server, &args, &token_request);
    world.bridge = FakeBridge::default().mint_failing(oauth_error(
        400,
        OauthErrorCode::InvalidRequest,
        "the envelope keys are missing",
    ));
    let flows = world.flows();
    let prepared = flows
        .prepare_code_grant(&context)
        .await
        .expect("the refusal is the reply");
    let GrantPrep::Reply(reply) = prepared else {
        panic!("a refused mint stops before the upstream");
    };
    assert_eq!(reply.status, StatusCode::BAD_REQUEST);
    assert_eq!(
        header_value(&reply, "cache-control"),
        Some("no-store".to_owned())
    );
    let body = json_body(&reply);
    assert_eq!(
        field(&body, "error"),
        Json::Text("invalid_request".to_owned())
    );
    assert_eq!(
        field(&body, "error_description"),
        Json::Text("the envelope keys are missing".to_owned())
    );
}

#[tokio::test]
async fn a_delegate_that_is_not_a_bridge_arms_no_mint() {
    let server = delegate_server("");
    let request = request();
    let args = token_args(&request, &server);
    let token_request = empty_client_auth();
    let context = code_context(&server, &args, &token_request);
    let world = World::default();
    let flows = world.flows();
    let GrantPrep::Ready(grant) = flows
        .prepare_code_grant(&context)
        .await
        .expect("a delegate without a bridge prepares")
    else {
        panic!("a delegate without a bridge is not answered early");
    };
    assert!(!grant.is_bridge);
    assert!(grant.mint_ready.is_none());
    assert!(world.bridge.calls.entries().is_empty());
}

#[tokio::test]
async fn an_empty_identity_nonce_is_forbidden() {
    let server = enforced(flow_server(""));
    let request = request();
    let world = World::default();
    let sealed = sealed_code(&world, SERVER, "user-1", Some(""));
    let mut args = token_args(&request, &server);
    args.code = Some(&sealed);
    args.code_verifier = Some("verifier");
    let token_request = empty_client_auth();
    let context = code_context(&server, &args, &token_request);
    let flows = world.flows();
    let error = flows
        .prepare_code_grant(&context)
        .await
        .expect_err("an empty nonce is no nonce");
    assert_eq!(error.status, StatusCode::FORBIDDEN);
    assert_eq!(
        field(&error.detail, "error"),
        Json::Text("oauth_identity_binding_failed".to_owned())
    );
}

#[tokio::test]
async fn an_empty_verifier_under_enforce_binding_is_forbidden() {
    let server = enforced(flow_server(""));
    let request = request();
    let world = World::default();
    let sealed = sealed_code(&world, SERVER, "user-1", Some("nonce-1"));
    let mut args = token_args(&request, &server);
    args.code = Some(&sealed);
    args.code_verifier = Some("");
    let token_request = empty_client_auth();
    let mut context = code_context(&server, &args, &token_request);
    context.request_user_id = Some("user-1");
    let flows = world.flows();
    let error = flows
        .prepare_code_grant(&context)
        .await
        .expect_err("an empty verifier is no verifier");
    assert_eq!(error.status, StatusCode::FORBIDDEN);
    assert_eq!(
        field(&error.detail, "error"),
        Json::Text("oauth_identity_binding_failed".to_owned())
    );
}

#[tokio::test]
async fn a_relay_with_an_empty_redirect_uri_is_a_bad_request() {
    let server = relay_server();
    let request = request();
    let mut args = token_args(&request, &server);
    args.redirect_uri = Some("");
    let token_request = empty_client_auth();
    let context = code_context(&server, &args, &token_request);
    let world = World::default();
    let flows = world.flows();
    let error = flows
        .prepare_code_grant(&context)
        .await
        .expect_err("an empty redirect_uri does not satisfy a relay");
    assert_eq!(error.status, StatusCode::BAD_REQUEST);
    assert_eq!(
        error.detail,
        Json::Text(
            "redirect_uri is required for the authorization_code grant on this server; send the same redirect_uri used on the authorization request"
                .to_owned()
        )
    );
}
