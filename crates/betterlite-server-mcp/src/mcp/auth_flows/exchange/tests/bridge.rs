use axum::http::StatusCode;
use betterlite_mcp::gateway_dcr::oauth_error::OauthErrorCode;
use betterlite_models::decisions::Json;

use crate::mcp::auth_flows::tests::testing::{
    FakeBridge, FakeForm, FixtureSetup as _, World, bridge_callback_server, field, header_value,
    json_body, oauth_error, token_args,
};
use crate::mcp::dcr_flows::tests::testing::{json, request};

use super::{exchange, sealed_code};
#[tokio::test]
async fn the_bridge_code_returns_the_minted_envelope() {
    let bridge = bridge_callback_server();
    let request = request();
    let mut world = World::default();
    let sealed = sealed_code(&world, "user-1");
    world = world.with_setup(|configured| {
        configured.form = FakeForm::default()
            .with_body(r#"{"access_token":"up-1","expires_in":3600,"refresh_token":"up-r"}"#);
    });
    let mut args = token_args(&request, &bridge);
    args.code = Some(&sealed);
    let reply = exchange(&world, args)
        .await
        .expect("the envelope is minted");
    assert_eq!(reply.status, StatusCode::OK);
    let body = json_body(&reply);
    assert_eq!(
        field(&body, "access_token"),
        Json::Text("bridge-access".to_owned())
    );
    assert_eq!(field(&body, "token_type"), Json::Text("Bearer".to_owned()));
    assert_eq!(field(&body, "expires_in"), json("900"));
    assert_eq!(
        field(&body, "refresh_token"),
        Json::Text("bridge-refresh".to_owned())
    );
    assert!(world.tokens.recorded_stores().is_empty());
    let finished = world.bridge.finished_mints();
    assert_eq!(finished.len(), 1);
    assert_eq!(finished[0].access_token.as_deref(), Some("up-1"));
}

#[tokio::test]
async fn the_bridge_identity_scopes_the_binding_and_nonce() {
    let bridge = bridge_callback_server();
    let request = request();
    let mut world = World::default();
    let sealed = sealed_code(&world, "user-1");
    world = world.with_setup(|configured| {
        configured.form =
            FakeForm::default().with_body(r#"{"access_token":"up-1","id_token":"up-id"}"#);
    });
    let mut args = token_args(&request, &bridge);
    args.code = Some(&sealed);
    exchange(&world, args)
        .await
        .expect("the envelope is minted");
    let seen = world.binding.seen_calls();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].user_id.as_deref(), Some("user-1"));
    assert_eq!(seen[0].expected_nonce.as_deref(), Some("nonce-1"));
    assert_eq!(seen[0].grant_type, "authorization_code");
    assert_eq!(seen[0].token_fields, vec!["id_token".to_owned()]);
}

#[tokio::test]
async fn the_bridge_finish_error_answers_the_client() {
    let bridge = bridge_callback_server();
    let request = request();
    let mut world = World::default();
    let sealed = sealed_code(&world, "user-1");
    world = world.with_setup(|configured| {
        configured.bridge = FakeBridge::default().finish_failing(oauth_error(
            400,
            OauthErrorCode::InvalidRequest,
            "cannot mint",
        ));
    });
    world = world.with_setup(|configured| {
        configured.form = FakeForm::default().with_body(r#"{"access_token":"up-1"}"#);
    });
    let mut args = token_args(&request, &bridge);
    args.code = Some(&sealed);
    let reply = exchange(&world, args)
        .await
        .expect("the refusal is the reply");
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
        Json::Text("cannot mint".to_owned())
    );
}

#[tokio::test]
async fn the_refresh_scope_is_added_to_the_minted_body() {
    let bridge = bridge_callback_server();
    let request = request();
    let mut args = token_args(&request, &bridge);
    args.grant_type = "refresh_token";
    args.refresh_token = Some("sealed-envelope");
    let mut world = World::default();
    world = world.with_setup(|configured| {
        configured.bridge = FakeBridge::default().with_upstream_scope("read");
    });
    world = world.with_setup(|configured| {
        configured.form =
            FakeForm::default().with_body(r#"{"access_token":"up-1","expires_in":3600}"#);
    });
    exchange(&world, args)
        .await
        .expect("the envelope is minted");
    let finished = world.bridge.finished_mints();
    assert_eq!(finished[0].scope.as_deref(), Some("read"));
    let calls = world.form.recorded();
    assert_eq!(
        calls[0].form.last(),
        Some(&("scope".to_owned(), "read".to_owned()))
    );
}

#[tokio::test]
async fn the_upstream_scope_is_kept_when_present() {
    let bridge = bridge_callback_server();
    let request = request();
    let mut args = token_args(&request, &bridge);
    args.grant_type = "refresh_token";
    args.refresh_token = Some("sealed-envelope");
    let mut world = World::default();
    world = world.with_setup(|configured| {
        configured.bridge = FakeBridge::default().with_upstream_scope("read");
    });
    world = world.with_setup(|configured| {
        configured.form =
            FakeForm::default().with_body(r#"{"access_token":"up-1","scope":"openid"}"#);
    });
    exchange(&world, args)
        .await
        .expect("the envelope is minted");
    let finished = world.bridge.finished_mints();
    assert_eq!(finished[0].scope.as_deref(), Some("openid"));
}

#[tokio::test]
async fn a_non_text_scope_does_not_take_the_refresh_scope() {
    let bridge = bridge_callback_server();
    let request = request();
    let mut args = token_args(&request, &bridge);
    args.grant_type = "refresh_token";
    args.refresh_token = Some("sealed-envelope");
    let mut world = World::default();
    world = world.with_setup(|configured| {
        configured.bridge = FakeBridge::default().with_upstream_scope("read");
    });
    world = world.with_setup(|configured| {
        configured.form = FakeForm::default().with_body(r#"{"access_token":"up-1","scope":0}"#);
    });
    exchange(&world, args)
        .await
        .expect("the envelope is minted");
    let finished = world.bridge.finished_mints();
    assert_eq!(finished[0].scope, None);
    let calls = world.form.recorded();
    assert_eq!(
        calls[0].form.last(),
        Some(&("scope".to_owned(), "read".to_owned()))
    );
}
