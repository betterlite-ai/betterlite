#![cfg(test)]

use std::time::{SystemTime, UNIX_EPOCH};

use super::{SessionCore, now_seconds};
use crate::completion::convert::CallWire;
use betterlite_models::provider_defaults_b::globals::GlobalCredentials;
use betterlite_sdk::completion_request::args::CompletionSettings;
use std::ptr;

#[test]
fn now_seconds_is_the_current_unix_time() {
    let before = i64::try_from(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("the time is after the epoch")
            .as_secs(),
    )
    .expect("the time fits in i64");
    let stamped = now_seconds();
    let after = i64::try_from(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("the time is after the epoch")
            .as_secs(),
    )
    .expect("the time fits in i64");
    assert!((before..=after).contains(&stamped));
}

#[test]
fn session_build_rejects_malformed_settings() {
    assert!(SessionCore::build("not json").is_err());
}

#[test]
fn session_scope_keeps_the_session_mcp_runner() {
    let core = SessionCore::build(r#"{"environment": {}}"#).unwrap();
    let scope = core.scope(GlobalCredentials::default());
    assert!(ptr::addr_eq(
        ptr::from_ref(scope.mcp),
        ptr::from_ref(&core.mcp)
    ));
}

#[test]
fn session_target_keeps_the_scope_mcp_runner() {
    let core = SessionCore::build(r#"{"environment": {}}"#).unwrap();
    let scope = core.scope(GlobalCredentials::default());
    let target = core
        .target(&scope, CompletionSettings::default(), Vec::new())
        .unwrap();
    assert!(ptr::eq(target.mcp, scope.mcp));
}

#[tokio::test]
async fn session_call_rejects_a_missing_model() {
    let core = SessionCore::build(r#"{"environment": {}}"#).unwrap();
    Box::pin(core.call(CallWire::default(), false))
        .await
        .expect_err("a completion without a model must fail");
}
