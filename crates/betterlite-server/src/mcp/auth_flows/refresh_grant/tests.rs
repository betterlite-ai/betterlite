#![cfg(test)]

use axum::http::StatusCode;
use betterlite_mcp::credential_contracts::token_endpoint_auth::TokenEndpointClientAuth;
use betterlite_mcp::gateway_dcr::oauth_error::OauthErrorCode;
use betterlite_mcp::oauth_identity_binding::RefreshOwnership;
use betterlite_mcp::server_record::MCPServer;
use betterlite_models::decisions::Json;
use secrecy::ExposeSecret as _;

use crate::mcp::auth_flows::tests::testing::{
    FakeBridge, World, bridge_callback_server, delegate_server, empty_client_auth, exposed, field,
    flow_server, header_value, json_body, oauth_error, token_args,
};
use crate::mcp::auth_flows::{GrantContext, GrantPrep};
use crate::mcp::dcr_flows::tests::testing::{PROXY_BASE, request};
use crate::mcp::oauth_routes::ports::{RequestParts, TokenArgs};

fn refresh_context<'flow>(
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

fn refresh_args<'flow>(request: &'flow RequestParts, server: &'flow MCPServer) -> TokenArgs<'flow> {
    let mut args = token_args(request, server);
    args.grant_type = "refresh_token";
    args
}

#[tokio::test]
async fn a_plain_refresh_presents_the_client_token() {
    let server = flow_server("");
    let request = request();
    let mut args = refresh_args(&request, &server);
    args.refresh_token = Some("caller-refresh");
    let token_request = empty_client_auth();
    let context = refresh_context(&server, &args, &token_request);
    let world = World::default();
    let flows = world.flows();
    let prepared = flows
        .prepare_refresh_grant(&context)
        .await
        .expect("a plain refresh prepares");
    let GrantPrep::Ready(grant) = prepared else {
        panic!("a plain refresh is not answered early");
    };
    assert_eq!(
        exposed(&grant.token_data),
        vec![
            ("grant_type".to_owned(), "refresh_token".to_owned()),
            ("refresh_token".to_owned(), "caller-refresh".to_owned()),
        ]
    );
    let Some(RefreshOwnership::Presented(token)) = grant.refresh_ownership else {
        panic!("a plain refresh presents its token");
    };
    assert_eq!(token.expose_secret(), "caller-refresh");
    assert_eq!(grant.refresh_scope, None);
    assert!(!grant.is_bridge);
    assert!(grant.mint_ready.is_none());
    assert!(grant.bridge_identity.is_none());
    assert!(world.bridge.calls.entries().is_empty());
}

#[tokio::test]
async fn a_missing_refresh_token_is_a_bad_request() {
    let server = flow_server("");
    let request = request();
    let args = refresh_args(&request, &server);
    let token_request = empty_client_auth();
    let context = refresh_context(&server, &args, &token_request);
    let world = World::default();
    let flows = world.flows();
    let error = flows
        .prepare_refresh_grant(&context)
        .await
        .expect_err("a refresh without its token is refused");
    assert_eq!(error.status, StatusCode::BAD_REQUEST);
    assert_eq!(
        error.detail,
        Json::Text("refresh_token is required for refresh_token grant".to_owned())
    );
}

#[tokio::test]
async fn an_empty_refresh_token_is_a_bad_request() {
    let server = flow_server("");
    let request = request();
    let mut args = refresh_args(&request, &server);
    args.refresh_token = Some("");
    let token_request = empty_client_auth();
    let context = refresh_context(&server, &args, &token_request);
    let world = World::default();
    let flows = world.flows();
    let error = flows
        .prepare_refresh_grant(&context)
        .await
        .expect_err("an empty refresh token is no token");
    assert_eq!(error.status, StatusCode::BAD_REQUEST);
    assert_eq!(
        error.detail,
        Json::Text("refresh_token is required for refresh_token grant".to_owned())
    );
}

#[tokio::test]
async fn the_caller_scope_joins_the_form() {
    let server = flow_server("");
    let request = request();
    let mut args = refresh_args(&request, &server);
    args.refresh_token = Some("caller-refresh");
    args.scope = Some("read");
    let token_request = empty_client_auth();
    let context = refresh_context(&server, &args, &token_request);
    let world = World::default();
    let flows = world.flows();
    let GrantPrep::Ready(grant) = flows
        .prepare_refresh_grant(&context)
        .await
        .expect("a scoped refresh prepares")
    else {
        panic!("a plain refresh is not answered early");
    };
    assert_eq!(
        exposed(&grant.token_data).last(),
        Some(&("scope".to_owned(), "read".to_owned()))
    );
    assert_eq!(grant.refresh_scope, Some("read".to_owned()));
}

#[tokio::test]
async fn an_empty_caller_scope_is_not_sent() {
    let server = flow_server("");
    let request = request();
    let mut args = refresh_args(&request, &server);
    args.refresh_token = Some("caller-refresh");
    args.scope = Some("");
    let token_request = empty_client_auth();
    let context = refresh_context(&server, &args, &token_request);
    let world = World::default();
    let flows = world.flows();
    let GrantPrep::Ready(grant) = flows
        .prepare_refresh_grant(&context)
        .await
        .expect("an unscoped refresh prepares")
    else {
        panic!("a plain refresh is not answered early");
    };
    assert_eq!(grant.token_data.len(), 2);
    assert_eq!(grant.refresh_scope, None);
}

#[tokio::test]
async fn a_bridge_refresh_opens_the_envelope() {
    let server = bridge_callback_server();
    let request = request();
    let mut args = refresh_args(&request, &server);
    args.refresh_token = Some("sealed-envelope");
    let token_request = empty_client_auth();
    let context = refresh_context(&server, &args, &token_request);
    let world = World::default();
    let flows = world.flows();
    let GrantPrep::Ready(grant) = flows
        .prepare_refresh_grant(&context)
        .await
        .expect("a bridge refresh prepares")
    else {
        panic!("a bridge refresh is not answered early");
    };
    assert!(grant.is_bridge);
    assert_eq!(
        exposed(&grant.token_data),
        vec![
            ("grant_type".to_owned(), "refresh_token".to_owned()),
            ("refresh_token".to_owned(), "upstream-refresh".to_owned()),
        ]
    );
    assert!(matches!(
        grant.refresh_ownership,
        Some(RefreshOwnership::Proven)
    ));
    let ready = grant.mint_ready.expect("the bridge mint is armed");
    assert_eq!(ready.identity.subject, "sealed-user");
    assert_eq!(
        world.bridge.calls.entries(),
        vec!["prepare_refresh test-oauth-1".to_owned()]
    );
}

#[tokio::test]
async fn a_bridge_refresh_refusal_answers_the_client() {
    let server = bridge_callback_server();
    let request = request();
    let mut args = refresh_args(&request, &server);
    args.refresh_token = Some("stale-envelope");
    let token_request = empty_client_auth();
    let context = refresh_context(&server, &args, &token_request);
    let mut world = World::default();
    world.bridge = FakeBridge::default().refresh_failing(oauth_error(
        400,
        OauthErrorCode::InvalidGrant,
        "the envelope is stale",
    ));
    let flows = world.flows();
    let prepared = flows
        .prepare_refresh_grant(&context)
        .await
        .expect("the refusal is the reply");
    let GrantPrep::Reply(reply) = prepared else {
        panic!("a refused envelope stops before the upstream");
    };
    assert_eq!(reply.status, StatusCode::BAD_REQUEST);
    assert_eq!(
        header_value(&reply, "cache-control"),
        Some("no-store".to_owned())
    );
    let body = json_body(&reply);
    assert_eq!(
        field(&body, "error"),
        Json::Text("invalid_grant".to_owned())
    );
    assert_eq!(
        field(&body, "error_description"),
        Json::Text("the envelope is stale".to_owned())
    );
}

#[tokio::test]
async fn the_upstream_scope_is_sent_when_the_caller_gives_none() {
    let server = bridge_callback_server();
    let request = request();
    let mut args = refresh_args(&request, &server);
    args.refresh_token = Some("sealed-envelope");
    let token_request = empty_client_auth();
    let context = refresh_context(&server, &args, &token_request);
    let mut world = World::default();
    world.bridge = FakeBridge::default().with_upstream_scope("read write");
    let flows = world.flows();
    let GrantPrep::Ready(grant) = flows
        .prepare_refresh_grant(&context)
        .await
        .expect("a bridge refresh prepares")
    else {
        panic!("a bridge refresh is not answered early");
    };
    assert_eq!(grant.refresh_scope, Some("read write".to_owned()));
    assert_eq!(
        exposed(&grant.token_data).last(),
        Some(&("scope".to_owned(), "read write".to_owned()))
    );
}

#[tokio::test]
async fn the_caller_scope_wins_over_the_upstream_scope() {
    let server = bridge_callback_server();
    let request = request();
    let mut args = refresh_args(&request, &server);
    args.refresh_token = Some("sealed-envelope");
    args.scope = Some("openid");
    let token_request = empty_client_auth();
    let context = refresh_context(&server, &args, &token_request);
    let mut world = World::default();
    world.bridge = FakeBridge::default().with_upstream_scope("read");
    let flows = world.flows();
    let GrantPrep::Ready(grant) = flows
        .prepare_refresh_grant(&context)
        .await
        .expect("a bridge refresh prepares")
    else {
        panic!("a bridge refresh is not answered early");
    };
    assert_eq!(grant.refresh_scope, Some("openid".to_owned()));
    assert_eq!(
        exposed(&grant.token_data).last(),
        Some(&("scope".to_owned(), "openid".to_owned()))
    );
}

#[tokio::test]
async fn a_delegate_that_is_not_a_bridge_presents_the_client_token() {
    let server = delegate_server("");
    let request = request();
    let mut args = refresh_args(&request, &server);
    args.refresh_token = Some("caller-refresh");
    let token_request = empty_client_auth();
    let context = refresh_context(&server, &args, &token_request);
    let world = World::default();
    let flows = world.flows();
    let GrantPrep::Ready(grant) = flows
        .prepare_refresh_grant(&context)
        .await
        .expect("a delegate without a bridge prepares")
    else {
        panic!("a delegate without a bridge is not answered early");
    };
    assert_eq!(
        exposed(&grant.token_data),
        vec![
            ("grant_type".to_owned(), "refresh_token".to_owned()),
            ("refresh_token".to_owned(), "caller-refresh".to_owned()),
        ]
    );
    let Some(RefreshOwnership::Presented(token)) = grant.refresh_ownership else {
        panic!("a delegate without a bridge presents its token");
    };
    assert_eq!(token.expose_secret(), "caller-refresh");
    assert!(!grant.is_bridge);
    assert!(grant.mint_ready.is_none());
    assert!(world.bridge.calls.entries().is_empty());
}

#[tokio::test]
async fn an_empty_upstream_scope_is_not_sent() {
    let server = bridge_callback_server();
    let request = request();
    let mut args = refresh_args(&request, &server);
    args.refresh_token = Some("sealed-envelope");
    let token_request = empty_client_auth();
    let context = refresh_context(&server, &args, &token_request);
    let mut world = World::default();
    world.bridge = FakeBridge::default().with_upstream_scope("");
    let flows = world.flows();
    let GrantPrep::Ready(grant) = flows
        .prepare_refresh_grant(&context)
        .await
        .expect("a bridge refresh prepares")
    else {
        panic!("a bridge refresh is not answered early");
    };
    assert_eq!(grant.refresh_scope, None);
    assert_eq!(grant.token_data.len(), 2);
}
