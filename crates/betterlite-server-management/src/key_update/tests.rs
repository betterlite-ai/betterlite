#![cfg(test)]

mod support;

use self::support::{Harness, request};
use super::run;
use crate::key_management::error::{CaughtFailure, DetailValue};
use crate::key_patch_fields::Row;
use crate::key_policy_fields::bad_request_for_alias;
use betterlite_db::budget_permission_rows::JsonData;
use rust_decimal::Decimal;

#[tokio::test]
async fn update_key() {
    let harness = Harness::default();
    let result = run(&harness, request(r#"{"key":"sk-original","spend":0}"#))
        .await
        .unwrap();
    assert_eq!(
        result.get("key"),
        Some(&JsonData::String("sk-original".to_owned()))
    );
    assert_eq!(
        harness.events.lock().unwrap().clone(),
        [
            "resolve",
            "authorize",
            "update_hook",
            "upperbound",
            "prepare",
            "alias",
            "unique",
            "rotation",
            "policy",
            "permission",
            "ordinary",
            "permission_cache",
            "key_cache",
            "groups",
            "memory",
            "redis",
            "event"
        ]
    );
    assert_eq!(
        harness.spend.lock().unwrap().as_slice(),
        &[(Decimal::ZERO, 60), (Decimal::ZERO, 60)]
    );
}

#[tokio::test]
async fn soft_budget_presence() {
    let harness = Harness::default();
    run(
        &harness,
        request(r#"{"key":"sk-original","soft_budget":null}"#),
    )
    .await
    .unwrap();
    assert!(
        harness
            .events
            .lock()
            .unwrap()
            .clone()
            .contains(&"transaction")
    );
    assert!(!harness.events.lock().unwrap().clone().contains(&"ordinary"));
    assert!(!harness.events.lock().unwrap().clone().contains(&"memory"));
}

#[tokio::test]
async fn none_response_after_event() {
    let mut harness = Harness::default();
    harness.response = None;
    let error = run(&harness, request(r#"{"key":"sk-original"}"#))
        .await
        .unwrap_err();
    assert_eq!(error.code, "400");
    assert_eq!(error.error_type, "auth_error");
    assert_eq!(
        harness.events.lock().unwrap().clone().last(),
        Some(&"event")
    );
}

#[tokio::test]
async fn hook_before_upperbounds() {
    let mut harness = Harness::default();
    harness.fail = Some("update_hook");
    run(&harness, request(r#"{"key":"sk-original","max_budget":1}"#))
        .await
        .unwrap_err();
    assert_eq!(
        harness.events.lock().unwrap().clone(),
        ["resolve", "authorize", "update_hook"]
    );
}

#[tokio::test]
async fn rotation_before_policy() {
    let mut harness = Harness::default();
    harness.fail = Some("policy");
    run(
        &harness,
        request(r#"{"key":"sk-original","auto_rotate":true,"rotation_interval":"1d"}"#),
    )
    .await
    .unwrap_err();
    assert_eq!(
        harness.events.lock().unwrap().clone().last(),
        Some(&"policy")
    );
    assert!(harness.events.lock().unwrap().clone().contains(&"rotation"));
    assert!(
        !harness
            .events
            .lock()
            .unwrap()
            .clone()
            .contains(&"permission")
    );
}

#[tokio::test]
async fn negative_max_budget() {
    let harness = Harness::default();
    let error = run(
        &harness,
        request(r#"{"key":"sk-original","max_budget":-1}"#),
    )
    .await
    .unwrap_err();
    assert_eq!(
        (error.code.as_str(), error.param.as_deref()),
        ("400", Some("None"))
    );
    assert!(harness.events.lock().unwrap().is_empty());
}

#[tokio::test]
async fn unchanged_alias_skips_format() {
    let mut harness = Harness::default();
    harness.fail = Some("alias");
    run(
        &harness,
        request(r#"{"key":"sk-original","key_alias":"old"}"#),
    )
    .await
    .unwrap();
    assert!(!harness.events.lock().unwrap().contains(&"alias"));
}

#[tokio::test]
async fn changed_alias_validated() {
    let mut harness = Harness::default();
    harness.fail = Some("alias");
    run(
        &harness,
        request(r#"{"key":"sk-original","key_alias":"new"}"#),
    )
    .await
    .unwrap_err();
    assert_eq!(harness.events.lock().unwrap().last(), Some(&"alias"));
}

#[tokio::test]
async fn response_key_and_row() {
    let mut harness = Harness::default();
    harness.response = Some(Row::from([(
        "key".to_owned(),
        JsonData::String("row-value".to_owned()),
    )]));
    let result = run(&harness, request(r#"{"key":"sk-original"}"#))
        .await
        .unwrap();
    assert_eq!(
        result.get("key"),
        Some(&JsonData::String("row-value".to_owned()))
    );
}

#[tokio::test]
async fn redis_failure_keeps_success() {
    let mut harness = Harness::default();
    harness.fail = Some("redis");
    run(&harness, request(r#"{"key":"sk-original","spend":2}"#))
        .await
        .unwrap();
    assert_eq!(harness.events.lock().unwrap().last(), Some(&"event"));
}

#[tokio::test]
async fn memory_failure_stops_event() {
    let mut harness = Harness::default();
    harness.fail = Some("memory");
    run(&harness, request(r#"{"key":"sk-original","spend":2}"#))
        .await
        .unwrap_err();
    assert_eq!(harness.events.lock().unwrap().last(), Some(&"memory"));
}

#[tokio::test]
async fn no_redis_memory_only() {
    let mut harness = Harness::default();
    harness.redis = false;
    run(&harness, request(r#"{"key":"sk-original","spend":2}"#))
        .await
        .unwrap();
    assert_eq!(
        harness.spend.lock().unwrap().as_slice(),
        &[(Decimal::from(2), 60)]
    );
}

#[tokio::test]
async fn sync_failure_after_eviction() {
    let mut harness = Harness::default();
    harness.fail = Some("groups");
    run(&harness, request(r#"{"key":"sk-original","spend":2}"#))
        .await
        .unwrap_err();
    let events = harness.events.lock().unwrap();
    assert_eq!(events.last(), Some(&"groups"));
    assert!(events.contains(&"ordinary"));
    assert!(events.contains(&"permission_cache"));
    assert!(events.contains(&"key_cache"));
    assert!(!events.contains(&"event"));
}

#[tokio::test]
async fn no_database_error() {
    let mut harness = Harness::default();
    harness.fail = Some("database");
    let error = run(&harness, request(r#"{"key":"sk-original"}"#))
        .await
        .unwrap_err();
    assert_eq!(error.code, "400");
    assert_eq!(harness.events.lock().unwrap().last(), Some(&"policy"));
}

#[test]
fn http_error_to_auth() {
    let error = super::error::caught(CaughtFailure::Http {
        status: 409,
        detail: DetailValue::Text("secret".to_owned()),
    });
    assert_eq!(error.code, "409");
    assert_eq!(error.error_type, "auth_error");
    assert_eq!(error.param.as_deref(), Some("None"));
    assert_eq!(error.message, "Authentication Error: key update failed");
    assert_eq!(error.openai_code.as_deref(), Some("409"));
    assert!(error.headers.is_empty());
    assert!(error.provider_specific_fields.is_empty());
}

#[test]
fn proxy_error_passthrough() {
    let proxy = bad_request_for_alias("invalid alias".to_owned());
    let error = super::error::caught(CaughtFailure::Proxy(proxy.clone()));
    assert_eq!(error, *proxy);
}

#[test]
fn unexpected_error_to_auth() {
    let error = super::error::caught(CaughtFailure::Failure {
        class: "ValueError",
        message: "secret".to_owned(),
    });
    assert_eq!(error.code, "400");
    assert_eq!(error.error_type, "auth_error");
    assert_eq!(error.param.as_deref(), Some("None"));
    assert_eq!(error.message, "Authentication Error: key update failed");
}
