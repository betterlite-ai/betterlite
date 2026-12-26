#![cfg(test)]

mod ordinary;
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
use crate::key_reassignment::existing_key::get_and_validate_existing_key;
use crate::key_update::changed_by::changed_by;
use crate::object_permissions::update::handle_update_object_permission_common;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::key_user_writes::hash::{hash_token, hash_token_if_needed};
use betterlite_error::proxy_enums::special_proxy_strings::LITELLM_PROXY_ADMIN_NAME;
use betterlite_server_base::key_fields::decode::decode_key_request;
use betterlite_server_base::key_fields::update::UpdateKeyRequest;
use betterlite_server_base::management_guards::amounts::Amount;
use chrono::Utc;
use rstest::rstest;
use rust_decimal::Decimal;
use secrecy::ExposeSecret;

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
    let harness = Harness::with_response(None);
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
    let harness = Harness::failing("update_hook");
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
    let harness = Harness::failing("policy");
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
    let harness = Harness::failing("alias");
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
    let harness = Harness::failing("alias");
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
    let harness = Harness::with_response(Some(Row::from([(
        "key".to_owned(),
        JsonData::String("row-value".to_owned()),
    )])));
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
    let harness = Harness::failing("redis");
    run(&harness, request(r#"{"key":"sk-original","spend":2}"#))
        .await
        .unwrap();
    assert_eq!(harness.events.lock().unwrap().last(), Some(&"event"));
}

#[tokio::test]
async fn memory_failure_stops_event() {
    let harness = Harness::failing("memory");
    run(&harness, request(r#"{"key":"sk-original","spend":2}"#))
        .await
        .unwrap_err();
    assert_eq!(harness.events.lock().unwrap().last(), Some(&"memory"));
}

#[tokio::test]
async fn no_redis_memory_only() {
    let harness = Harness::without_redis();
    run(&harness, request(r#"{"key":"sk-original","spend":2}"#))
        .await
        .unwrap();
    assert_eq!(
        harness.spend.lock().unwrap().as_slice(),
        &[(Decimal::from(2_u32), 60)]
    );
}

#[tokio::test]
async fn sync_failure_after_eviction() {
    let harness = Harness::failing("groups");
    run(&harness, request(r#"{"key":"sk-original","spend":2}"#))
        .await
        .unwrap_err();
    let events = harness.events.lock().unwrap().clone();
    assert_eq!(events.last(), Some(&"groups"));
    assert!(events.contains(&"ordinary"));
    assert!(events.contains(&"permission_cache"));
    assert!(events.contains(&"key_cache"));
    assert!(!events.contains(&"event"));
}

#[tokio::test]
async fn no_database_error() {
    let harness = Harness::failing("database");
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
    let result = run(&harness, request(r#"{"key_alias":"old"}"#))
        .await
        .unwrap();
    assert_eq!(
        result.get("key"),
        Some(&JsonData::String(hash_token("sk-original")))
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
    let decoded = decode_key_request(br#"{"spend":0}"#).unwrap();
    let decode_error = match UpdateKeyRequest::read(&decoded) {
        Ok(_request) => panic!("a request without a key or alias must fail"),
        Err(error) => error,
    };
    assert_eq!(
        decode_error.to_string(),
        "either key or key_alias must be provided"
    );
    let failure =
        super::error::resolve_failure(&KeyReassignmentError::from(KeyPatchError::KeyNotFound));
    let error = super::error::caught(failure);
    assert_eq!(error.code, "404");
    assert_eq!(error.param.as_deref(), Some("key"));
    assert_eq!(error.error_type, "not_found_error");
    assert_eq!(error.message, "Key not found.");
}

#[tokio::test]
async fn ambiguous_alias() {
    let db = TestDatabase::start().await;
    seed_duplicate(&db, "sk-first").await;
    seed_duplicate(&db, "sk-second").await;
    let rejected = get_and_validate_existing_key(None, Some("duplicated"), Some(db.prisma()))
        .await
        .unwrap_err();
    let failure = super::error::resolve_failure(&rejected);
    let error = super::error::caught(failure);
    assert_eq!(error.code, "400");
    assert_eq!(error.param.as_deref(), Some("key_alias"));
    assert_eq!(error.error_type, "bad_request_error");
    assert!(
        error
            .message
            .contains("Multiple keys share key_alias='duplicated'")
    );
    db.close().await;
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
    let without = changed_by(Some("owner@example.com"), None);
    assert_eq!(without.write, "owner@example.com");
    assert_eq!(without.event, None);
    let admin = changed_by(None, Some("auditor"));
    assert_eq!(admin.write, LITELLM_PROXY_ADMIN_NAME);
    assert_eq!(admin.event, Some("auditor"));
}

#[tokio::test]
async fn postgres_pinned_rows() {
    let db = TestDatabase::start().await;
    let hashed = hash_token("sk-live");
    db.seed_budget("budget-1", Some(1.0_f64)).await;
    db.seed_permission("perm-1").await;
    db.seed_key(SeedKey {
        token: &hashed,
        key_alias: Some("pinned"),
        metadata: "{}",
        budget_id: Some("budget-1"),
        team_id: None,
    })
    .await;
    let existing = get_and_validate_existing_key(Some("sk-live"), None, Some(db.prisma()))
        .await
        .unwrap();
    assert_eq!(
        existing.token.as_ref().map(ExposeSecret::expose_secret),
        Some(hashed.as_str())
    );
    assert_eq!(existing.key_alias.as_deref(), Some("pinned"));
    assert_pinned_write(&db, &hashed).await;
    ordinary::writes(&db).await;
    db.close().await;
}

#[tokio::test]
async fn postgres_failure_effects() {
    let db = TestDatabase::start().await;
    let hashed = hash_token("sk-fail");
    db.seed_budget("budget-1", Some(1.0_f64)).await;
    db.seed_key(SeedKey {
        token: &hashed,
        key_alias: Some("ok"),
        metadata: "{}",
        budget_id: Some("budget-1"),
        team_id: None,
    })
    .await;
    prepare_permission(&db).await;
    assert_rollback(&db, &hashed).await;
    ordinary::retries(&db).await;
    db.close().await;
}

async fn assert_pinned_write(db: &TestDatabase, hashed: &str) {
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
    let expected = values.clone();
    let write = budget_write("sk-live", Decimal::new(5, 0), values);
    let outcome = update_key_row_with_soft_budget(db.prisma(), &write)
        .await
        .unwrap();
    assert_eq!(outcome.token, hashed);
    let stored = db.key_row(hashed).await.expect("the updated key row");
    for row in [&outcome.data, &stored] {
        for (column, value) in &expected {
            assert_eq!(row.get(column), Some(value));
        }
        assert!(matches!(
            row.get("settings_updated_at"),
            Some(JsonData::String(_))
        ));
    }
    assert!(matches!(
        outcome.data.get("object_permission"),
        Some(JsonData::Object(_))
    ));
    assert_eq!(hash_token_if_needed(hashed), hashed);
}

fn budget_write(key: &str, soft_budget: Decimal, values: Row) -> KeyPatchWrite<'_> {
    KeyPatchWrite {
        key,
        soft_budget: Some(Amount::Finite(soft_budget)),
        values,
        existing_budget_id: Some("budget-1"),
        changed_by: "admin",
        now: Utc::now(),
    }
}

async fn prepare_permission(db: &TestDatabase) {
    let mut prepared = Row::from([(
        "object_permission".to_owned(),
        JsonData::Object(BTreeMap::from([(
            "mcp_servers".to_owned(),
            JsonData::Array(Vec::new()),
        )])),
    )]);
    let prepared_id =
        handle_update_object_permission_common(&mut prepared, None, Some(db.prisma()), &[])
            .await
            .unwrap();
    assert!(prepared_id.is_some());
}

async fn assert_rollback(db: &TestDatabase, hashed: &str) {
    let before = budget_rows(db, hashed).await;
    let values = Row::from([(
        "key_alias".to_owned(),
        JsonData::String("rejected".to_owned()),
    )]);
    let write = budget_write("sk-fail", Decimal::new(9, 0), values);
    update_key_row_with_soft_budget(db.prisma(), &write)
        .await
        .err()
        .unwrap();
    let after = budget_rows(db, hashed).await;
    assert_eq!(after, before);
    assert_eq!(db.permission_count().await, 1);
}

async fn budget_rows(db: &TestDatabase, hashed: &str) -> (Row, Row) {
    let key = db.key_row(hashed).await.expect("the key row");
    let budget = db.budget_row("budget-1").await.expect("the budget row");
    (key, budget)
}

async fn seed_duplicate(db: &TestDatabase, token: &str) {
    let hashed = hash_token(token);
    db.seed_key(SeedKey {
        token: &hashed,
        key_alias: Some("duplicated"),
        metadata: "{}",
        budget_id: None,
        team_id: None,
    })
    .await;
}

#[tokio::test]
async fn null_spend_keeps_counter() {
    let harness = Harness::default();
    harness
        .spend
        .lock()
        .unwrap()
        .push((Decimal::from(7_u32), 13));
    run(&harness, request(r#"{"key":"sk-original","spend":null}"#))
        .await
        .unwrap();
    assert_eq!(*harness.spend.lock().unwrap(), [(Decimal::from(7_u32), 13)]);
    assert_eq!(harness.events.lock().unwrap().last(), Some(&"event"));
}

#[tokio::test]
async fn zero_budgets_are_valid() {
    let harness = Harness::default();
    let response = run(
        &harness,
        request(r#"{"key":"sk-original","max_budget":0,"soft_budget":0}"#),
    )
    .await
    .unwrap();
    assert_eq!(
        response.get("key"),
        Some(&JsonData::String(String::from("sk-original")))
    );
    assert!(harness.events.lock().unwrap().contains(&"transaction"));
}

#[tokio::test]
async fn negative_soft_budget_before_resolution() {
    let harness = Harness::default();
    let error = run(
        &harness,
        request(r#"{"key":"sk-original","soft_budget":-1}"#),
    )
    .await
    .unwrap_err();
    assert_eq!(error.code, "400");
    assert_eq!(error.error_type, "auth_error");
    assert!(harness.events.lock().unwrap().is_empty());
}

#[test]
fn prisma_record_carries_the_token_relations() {
    let fields = Row::from([
        ("org_id".to_owned(), JsonData::String("org-1".to_owned())),
        ("object_permission".to_owned(), JsonData::Object(Row::new())),
    ]);
    let stored = vec![JsonData::String("policy-one".to_owned())];
    let record = super::record::prisma_record(fields, stored);
    assert!(!record.contains_key("org_id"));
    assert_eq!(
        record.get("organization_id"),
        Some(&JsonData::String("org-1".to_owned()))
    );
    assert_eq!(
        record.get("policies"),
        Some(&JsonData::Array(vec![JsonData::String(
            "policy-one".to_owned()
        )]))
    );
    assert_eq!(
        record.get("litellm_organization_table"),
        Some(&JsonData::Null)
    );
    assert_eq!(record.get("litellm_project_table"), Some(&JsonData::Null));
    assert_eq!(record.get("jwt_key_mappings"), Some(&JsonData::Null));
}

#[test]
fn prisma_record_carries_the_permission_relations() {
    let permission = Row::from([("mcp_servers".to_owned(), JsonData::Array(Vec::new()))]);
    let fields = Row::from([("object_permission".to_owned(), JsonData::Object(permission))]);
    let record = super::record::prisma_record(fields, Vec::new());
    let Some(JsonData::Object(loaded)) = record.get("object_permission") else {
        panic!("the permission stays an object");
    };
    assert_eq!(loaded.get("agents_table"), Some(&JsonData::Null));
    assert_eq!(loaded.get("end_users"), Some(&JsonData::Null));
    assert_eq!(loaded.get("organizations"), Some(&JsonData::Null));
    assert_eq!(loaded.get("projects"), Some(&JsonData::Null));
    assert_eq!(loaded.get("teams"), Some(&JsonData::Null));
    assert_eq!(loaded.get("users"), Some(&JsonData::Null));
    assert_eq!(loaded.get("verification_tokens"), Some(&JsonData::Null));
    assert_eq!(
        loaded.get("mcp_servers"),
        Some(&JsonData::Array(Vec::new()))
    );
}

#[test]
fn prisma_record_defaults_an_absent_organization_and_permission() {
    let record = super::record::prisma_record(Row::new(), Vec::new());
    assert_eq!(record.get("organization_id"), Some(&JsonData::Null));
    assert_eq!(record.get("policies"), Some(&JsonData::Array(Vec::new())));
    assert!(!record.contains_key("object_permission"));
}

#[test]
fn policies_reads_the_stored_list_and_defaults_to_empty() {
    let stored = Row::from([(
        String::from("policies"),
        JsonData::Array(vec![
            JsonData::String(String::from("one")),
            JsonData::String(String::from("two")),
        ]),
    )]);
    assert_eq!(
        super::record::policies(Some(&stored)),
        [
            JsonData::String(String::from("one")),
            JsonData::String(String::from("two"))
        ]
    );
    let null = Row::from([(String::from("policies"), JsonData::Null)]);
    assert!(super::record::policies(Some(&null)).is_empty());
    let missing = Row::new();
    assert!(super::record::policies(Some(&missing)).is_empty());
    assert!(super::record::policies(None).is_empty());
}
