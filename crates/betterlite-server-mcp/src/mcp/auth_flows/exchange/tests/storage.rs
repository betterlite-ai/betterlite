use axum::http::StatusCode;

use crate::mcp::auth_flows::tests::testing::{
    FakeForm, FakeTokens, FixtureSetup as _, World, flow_server, token_args,
};
use crate::mcp::dcr_flows::tests::testing::{SERVER, request, store_failure};

use super::{exchange, sealed_code};
#[tokio::test]
async fn a_sealed_identity_stores_the_token_for_its_user() {
    let plain = flow_server("");
    let request = request();
    let mut world = World::default();
    let sealed = sealed_code(&world, "user-1");
    world = world.with_setup(|configured| {
        configured.users.can_store = true;
    });
    world = world.with_setup(|configured| {
        configured.form = FakeForm::default().with_body(
        r#"{"access_token":"up-1","expires_in":3600,"refresh_token":"r-1","scope":"read write"}"#,
    );
    });
    let mut args = token_args(&request, &plain);
    args.code = Some(&sealed);
    exchange(&world, args)
        .await
        .expect("the token is relayed and stored");
    let stores = world.tokens.recorded_stores();
    assert_eq!(stores.len(), 1);
    assert_eq!(stores[0].user_id, "user-1");
    assert_eq!(stores[0].access_token, "up-1");
    assert_eq!(stores[0].refresh_token.as_deref(), Some("r-1"));
    assert_eq!(stores[0].expires_in, Some(3600));
    assert_eq!(
        stores[0].scopes,
        Some(vec!["read".to_owned(), "write".to_owned()])
    );
    let warms = world.tokens.recorded_warms();
    assert_eq!(warms.len(), 1);
    assert_eq!(warms[0].access_token, "up-1");
    assert_eq!(warms[0].expires_in, Some(3600));
    assert_eq!(
        world.users.calls.entries(),
        vec![
            "extract".to_owned(),
            format!("can_store Some(\"user-1\") {SERVER}"),
        ]
    );
}

#[tokio::test]
async fn a_denied_storage_is_not_fatal() {
    let plain = flow_server("");
    let request = request();
    let mut world = World::default();
    let sealed = sealed_code(&world, "user-1");
    world = world.with_setup(|configured| {
        configured.form = FakeForm::default().with_body(r#"{"access_token":"up-1"}"#);
    });
    let mut args = token_args(&request, &plain);
    args.code = Some(&sealed);
    let reply = exchange(&world, args)
        .await
        .expect("a denied store never fails the reply");
    assert_eq!(reply.status, StatusCode::OK);
    assert!(world.tokens.recorded_stores().is_empty());
    assert_eq!(
        world.users.calls.entries(),
        vec![
            "extract".to_owned(),
            format!("can_store Some(\"user-1\") {SERVER}"),
        ]
    );
}

#[tokio::test]
async fn a_storage_failure_is_not_fatal() {
    let plain = flow_server("");
    let request = request();
    let mut world = World::default();
    let sealed = sealed_code(&world, "user-1");
    world = world.with_setup(|configured| {
        configured.users.can_store = true;
    });
    world = world.with_setup(|configured| {
        configured.tokens = FakeTokens::store_failing(store_failure("db down"));
    });
    world = world.with_setup(|configured| {
        configured.form = FakeForm::default().with_body(r#"{"access_token":"up-1"}"#);
    });
    let mut args = token_args(&request, &plain);
    args.code = Some(&sealed);
    let reply = exchange(&world, args)
        .await
        .expect("a failing store never fails the reply");
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(world.tokens.recorded_stores().len(), 1);
    assert!(world.tokens.recorded_warms().is_empty());
}

#[tokio::test]
async fn a_warm_failure_is_not_fatal() {
    let plain = flow_server("");
    let request = request();
    let mut world = World::default();
    let sealed = sealed_code(&world, "user-1");
    world = world.with_setup(|configured| {
        configured.users.can_store = true;
    });
    world = world.with_setup(|configured| {
        configured.tokens = FakeTokens::warm_failing(store_failure("cache down"));
    });
    world = world.with_setup(|configured| {
        configured.form = FakeForm::default().with_body(r#"{"access_token":"up-1"}"#);
    });
    let mut args = token_args(&request, &plain);
    args.code = Some(&sealed);
    let reply = exchange(&world, args)
        .await
        .expect("a failing warm never fails the reply");
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(world.tokens.recorded_stores().len(), 1);
    assert_eq!(world.tokens.recorded_warms().len(), 1);
}

#[tokio::test]
async fn a_matching_credential_owner_stores_the_token() {
    let plain = flow_server("");
    let request = request();
    let mut world = World::default();
    world = world.with_setup(|configured| {
        configured.users.extracted = Some("user-1".to_owned());
    });
    world = world.with_setup(|configured| {
        configured.users.credential_user = Some("user-1".to_owned());
    });
    world = world.with_setup(|configured| {
        configured.form = FakeForm::default().with_body(r#"{"access_token":"up-1"}"#);
    });
    let args = token_args(&request, &plain);
    exchange(&world, args)
        .await
        .expect("the request user stores its own token");
    let stores = world.tokens.recorded_stores();
    assert_eq!(stores.len(), 1);
    assert_eq!(stores[0].user_id, "user-1");
    assert_eq!(
        world.users.calls.entries(),
        vec!["extract".to_owned(), format!("credential_user {SERVER}"),]
    );
}

#[tokio::test]
async fn a_mismatched_credential_owner_does_not_store() {
    let plain = flow_server("");
    let request = request();
    let mut world = World::default();
    world = world.with_setup(|configured| {
        configured.users.extracted = Some("user-1".to_owned());
    });
    world = world.with_setup(|configured| {
        configured.users.credential_user = Some("user-2".to_owned());
    });
    world = world.with_setup(|configured| {
        configured.form = FakeForm::default().with_body(r#"{"access_token":"up-1"}"#);
    });
    let args = token_args(&request, &plain);
    exchange(&world, args)
        .await
        .expect("a mismatched owner never fails the reply");
    assert!(world.tokens.recorded_stores().is_empty());
}

#[tokio::test]
async fn the_binding_proof_reaches_the_stored_row() {
    let plain = flow_server("");
    let request = request();
    let mut world = World::default();
    world = world.with_setup(|configured| {
        configured.users.extracted = Some("user-1".to_owned());
    });
    world = world.with_setup(|configured| {
        configured.users.credential_user = Some("user-1".to_owned());
    });
    world = world.with_setup(|configured| {
        configured.binding.proof = Some("proof-1".to_owned());
    });
    world = world.with_setup(|configured| {
        configured.form = FakeForm::default().with_body(r#"{"access_token":"up-1"}"#);
    });
    let args = token_args(&request, &plain);
    exchange(&world, args)
        .await
        .expect("the request user stores its own token");
    let stores = world.tokens.recorded_stores();
    assert_eq!(stores.len(), 1);
    assert_eq!(stores[0].server_id, SERVER);
    assert_eq!(stores[0].proof.as_deref(), Some("proof-1"));
}
