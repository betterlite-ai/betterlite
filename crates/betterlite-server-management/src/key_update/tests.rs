#![cfg(test)]

mod support;

use std::collections::BTreeMap;

use self::support::{Harness, request};
use super::run;
use crate::key_management::error::{CaughtFailure, DetailValue};
use crate::key_patch_fields::Row;
use crate::key_patch_fields::error::KeyPatchError;
use crate::key_patch_fields::fixtures::database::{SeedKey, TestDatabase};
use crate::key_patch_fields::soft_budget::{MAX_BUDGET, validate_budget};
use crate::key_patch_fields::transaction::{KeyPatchWrite, update_key_row_with_soft_budget};
use crate::key_policy_fields::bad_request_for_alias;
use crate::key_reassignment::error::KeyReassignmentError;
use crate::key_update::changed_by::changed_by;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::key_user_writes::hash::{hash_token, hash_token_if_needed};
use betterlite_error::proxy_enums::special_proxy_strings::LITELLM_PROXY_ADMIN_NAME;
use betterlite_server_base::key_fields::decode::decode_key_request;
use betterlite_server_base::key_fields::update::UpdateKeyRequest;
use betterlite_server_base::management_guards::amounts::Amount;
use chrono::Utc;
use rstest::rstest;
use rust_decimal::Decimal;
use secrecy::ExposeSecret as _;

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
    assert_eq!(*error, *proxy);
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

#[tokio::test]
async fn update_by_alias() {
    let harness = Harness::default();
    // the existing-key read resolved the alias to the stored row, which names no request key of its own
    let result = run(&harness, request(r#"{"key_alias":"old"}"#))
        .await
        .unwrap();
    assert_eq!(
        result.get("key"),
        Some(&JsonData::String("stored-hash".to_owned()))
    );
    assert_eq!(
        harness.events.lock().unwrap().clone(),
        [
            "resolve",
            "authorize",
            "update_hook",
            "upperbound",
            "prepare",
            "unique",
            "rotation",
            "policy",
            "permission",
            "ordinary",
            "permission_cache",
            "key_cache",
            "groups",
            "event"
        ]
    );
}

#[tokio::test]
async fn missing_key() {
    // a request with neither identifier never reaches the update body
    let decoded = decode_key_request(br#"{"spend":0}"#).unwrap();
    let error = match UpdateKeyRequest::read(&decoded) {
        Ok(_request) => panic!("a request without a key or alias must fail"),
        Err(error) => error,
    };
    assert_eq!(
        error.to_string(),
        "either key or key_alias must be provided"
    );
    // a token that matches no row is the source's 404 carried on the key param
    let failure =
        super::error::resolve_failure(&KeyReassignmentError::from(KeyPatchError::KeyNotFound));
    let error = super::error::caught(failure);
    assert_eq!(error.code, "404");
    assert_eq!(error.param.as_deref(), Some("key"));
    assert_eq!(error.error_type, "not_found_error");
    assert_eq!(error.message, "Key not found.");
}

#[test]
fn ambiguous_alias() {
    let failure = super::error::resolve_failure(&KeyReassignmentError::AliasAmbiguous {
        alias: "duplicated".to_owned(),
    });
    let error = super::error::caught(failure);
    assert_eq!(error.code, "400");
    assert_eq!(error.param.as_deref(), Some("key_alias"));
    assert_eq!(error.error_type, "bad_request_error");
    assert!(
        error
            .message
            .contains("Multiple keys share key_alias='duplicated'")
    );
}

#[tokio::test]
async fn unauthorized_update() {
    let harness = Harness::failing("authorize");
    let error = run(&harness, request(r#"{"key":"sk-original","max_budget":1}"#))
        .await
        .unwrap_err();
    assert_eq!(error.code, "403");
    assert_eq!(error.error_type, "auth_error");
    assert_eq!(
        harness.events.lock().unwrap().clone(),
        ["resolve", "authorize"]
    );
}

#[rstest]
#[case::nan(Amount::Nan)]
#[case::infinity(Amount::PositiveInfinity)]
fn nonfinite_max_budget(#[case] amount: Amount) {
    let rejected = validate_budget(MAX_BUDGET, Some(amount)).unwrap_err();
    let error = super::error::caught(CaughtFailure::from(rejected));
    assert_eq!(error.code, "400");
    assert_eq!(error.error_type, "auth_error");
    // a finite budget passes the same guard
    validate_budget(MAX_BUDGET, Some(Amount::Finite(Decimal::new(5, 0)))).unwrap();
}

#[tokio::test]
async fn policy_hook_rejection() {
    let harness = Harness::failing("policy");
    let error = run(&harness, request(r#"{"key":"sk-original","spend":1}"#))
        .await
        .unwrap_err();
    assert_eq!(error.code, "403");
    let events = harness.events.lock().unwrap().clone();
    assert_eq!(events.last(), Some(&"policy"));
    assert!(!events.contains(&"permission"));
    assert!(!events.contains(&"ordinary"));
    assert!(!events.contains(&"event"));
}

#[test]
fn changed_by_event_header() {
    let with_header = changed_by(Some("owner@example.com"), Some("auditor"));
    assert_eq!(with_header.write, "owner@example.com");
    assert_eq!(with_header.event, Some("auditor"));
    // an update without the header still writes its changed_by, but the event carries none
    let without = changed_by(Some("owner@example.com"), None);
    assert_eq!(without.write, "owner@example.com");
    assert_eq!(without.event, None);
    // a request made by the proxy admin itself names the admin for the budget row
    let admin = changed_by(None, Some("auditor"));
    assert_eq!(admin.write, LITELLM_PROXY_ADMIN_NAME);
    assert_eq!(admin.event, Some("auditor"));
}

#[tokio::test]
async fn postgres_pinned_rows() {
    let db = TestDatabase::start().await;
    let hashed = hash_token("sk-live");
    db.seed_budget("budget-1", Some(1.0)).await;
    db.seed_permission("perm-1").await;
    db.seed_key(SeedKey {
        token: &hashed,
        key_alias: Some("pinned"),
        metadata: "{}",
        budget_id: Some("budget-1"),
        team_id: None,
    })
    .await;
    // the read hashes the presented token before it looks the row up
    let existing = crate::key_reassignment::existing_key::get_and_validate_existing_key(
        Some("sk-live"),
        None,
        Some(db.prisma()),
    )
    .await
    .unwrap();
    assert_eq!(
        existing.token.as_ref().map(|token| token.expose_secret()),
        Some(hashed.as_str())
    );
    assert_eq!(existing.key_alias.as_deref(), Some("pinned"));
    let values = Row::from([
        (
            "key_alias".to_owned(),
            JsonData::String("renamed".to_owned()),
        ),
        (
            "object_permission_id".to_owned(),
            JsonData::String("perm-1".to_owned()),
        ),
    ]);
    let write = KeyPatchWrite {
        key: "sk-live",
        soft_budget: Some(Amount::Finite(Decimal::new(5, 0))),
        values,
        existing_budget_id: Some("budget-1"),
        changed_by: "admin",
        now: Utc::now(),
    };
    let outcome = update_key_row_with_soft_budget(db.prisma(), &write)
        .await
        .unwrap();
    assert_eq!(outcome.token, hashed);
    assert!(matches!(
        outcome.data.get("settings_updated_at"),
        Some(JsonData::String(_))
    ));
    assert!(matches!(
        outcome.data.get("object_permission"),
        Some(JsonData::Object(_))
    ));
    let stored = db.key_row(&hashed).await.expect("the updated key row");
    assert_eq!(
        stored.get("key_alias"),
        Some(&JsonData::String("renamed".to_owned()))
    );
    assert_eq!(
        stored.get("object_permission_id"),
        Some(&JsonData::String("perm-1".to_owned()))
    );
    assert!(matches!(
        stored.get("settings_updated_at"),
        Some(JsonData::String(_))
    ));
    // spend:key:<hash> keeps the same stable hash the row and the cache eviction use
    assert_eq!(hash_token_if_needed(&hashed), hashed);
    db.close().await;
}

#[tokio::test]
async fn postgres_failure_effects() {
    let db = TestDatabase::start().await;
    let hashed = hash_token("sk-fail");
    db.seed_budget("budget-1", Some(1.0)).await;
    db.seed_key(SeedKey {
        token: &hashed,
        key_alias: Some("ok"),
        metadata: "{}",
        budget_id: Some("budget-1"),
        team_id: None,
    })
    .await;
    // object-permission preparation writes its row before the key row, and that row survives the later failure
    let mut prepared = Row::from([(
        "object_permission".to_owned(),
        JsonData::Object(BTreeMap::from([(
            "mcp_servers".to_owned(),
            JsonData::Array(Vec::new()),
        )])),
    )]);
    let prepared_id = crate::object_permissions::update::handle_update_object_permission_common(
        &mut prepared,
        None,
        Some(db.prisma()),
        &[],
    )
    .await
    .unwrap();
    assert!(prepared_id.is_some());
    // the row constraint rejects the alias, so the key write fails after the budget update in the same transaction
    let write = KeyPatchWrite {
        key: "sk-fail",
        soft_budget: Some(Amount::Finite(Decimal::new(9, 0))),
        values: Row::from([(
            "key_alias".to_owned(),
            JsonData::String("rejected".to_owned()),
        )]),
        existing_budget_id: Some("budget-1"),
        changed_by: "admin",
        now: Utc::now(),
    };
    assert!(
        update_key_row_with_soft_budget(db.prisma(), &write)
            .await
            .is_err()
    );
    let budget = db.budget_row("budget-1").await.expect("the budget row");
    match budget.get("soft_budget") {
        Some(JsonData::Number(value)) => assert_eq!(value.as_f64(), Some(1.0_f64)),
        other => panic!("soft_budget is a number, got {other:?}"),
    }
    let stored = db.key_row(&hashed).await.expect("the key row");
    assert_eq!(
        stored.get("key_alias"),
        Some(&JsonData::String("ok".to_owned()))
    );
    // the prepared permission row is not part of the rolled-back transaction
    assert_eq!(db.permission_count().await, 1);
    db.close().await;
}
