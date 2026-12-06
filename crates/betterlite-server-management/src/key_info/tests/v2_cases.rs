use betterlite_auth::user_roles::UserRole;
use betterlite_db::budget_permission_rows::JsonData;

use super::super::info::info;
use super::super::v2::{dump_or_row, info_v2, malformed_request_exception};
use super::support::{
    Hours, caller, fake_source, fake_spend, info_fields, json, no_teams, now, row, sha256, text,
    v2_fields,
};
use crate::proxy_request_contracts::key::KeyRequest;

fn key_request(keys: Option<&[&str]>, aliases: Option<&[&str]>) -> KeyRequest {
    KeyRequest {
        keys: keys.map(|values| values.iter().map(|value| (*value).to_owned()).collect()),
        key_aliases: aliases.map(|values| values.iter().map(|value| (*value).to_owned()).collect()),
    }
}

#[tokio::test]
async fn v2_aliases_only() {
    let source = fake_source();
    *source.aliases.lock().unwrap() = vec![row(
        r#"{"token":"hash-alias","user_id":"owner-1","key_alias":"alias-a"}"#,
    )];
    *source.tokens.lock().unwrap() = vec![row(
        r#"{"token":"hash-alias","user_id":"owner-1","key_alias":"alias-a"}"#,
    )];
    let spend = fake_spend();
    let auth = caller(Some(UserRole::ProxyAdmin), Some("sk-admin"), None);
    let durations = Hours;
    let request = key_request(None, Some(&["alias-a"]));
    let response = info_v2(
        &source,
        &spend,
        &auth,
        &request,
        &no_teams(),
        now(),
        &durations,
    )
    .await
    .unwrap();
    assert_eq!(response.key, JsonData::Null);
    assert_eq!(
        *source.alias_reads.lock().unwrap(),
        [vec![String::from("alias-a")]]
    );
    assert_eq!(
        *source.token_reads.lock().unwrap(),
        [vec![String::from("hash-alias")]]
    );
    let entries = v2_fields(&response);
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].get("key_alias"), Some(&text("alias-a")));
    assert!(!entries[0].contains_key("token"));
}

#[tokio::test]
async fn v2_keys_plus_aliases() {
    let source = fake_source();
    *source.aliases.lock().unwrap() = vec![row(
        r#"{"token":"hash-two","user_id":"owner-1","key_alias":"alias-b"}"#,
    )];
    let hashed_one = sha256("sk-one");
    *source.tokens.lock().unwrap() = vec![row(&format!(
        r#"{{"token":"{hashed_one}","user_id":"owner-1"}}"#
    ))];
    let spend = fake_spend();
    let auth = caller(Some(UserRole::ProxyAdmin), Some("sk-admin"), None);
    let durations = Hours;
    let request = key_request(Some(&["sk-one"]), Some(&["alias-b"]));
    let response = info_v2(
        &source,
        &spend,
        &auth,
        &request,
        &no_teams(),
        now(),
        &durations,
    )
    .await
    .unwrap();
    assert_eq!(response.key, JsonData::Array(vec![text("sk-one")]));
    assert_eq!(
        *source.token_reads.lock().unwrap(),
        [vec![hashed_one, String::from("hash-two")]]
    );
}

#[tokio::test]
async fn v2_unknown_alias_no_unbounded_query() {
    let source = fake_source();
    let spend = fake_spend();
    let auth = caller(Some(UserRole::ProxyAdmin), Some("sk-admin"), None);
    let durations = Hours;
    let request = key_request(None, Some(&["unknown"]));
    let response = info_v2(
        &source,
        &spend,
        &auth,
        &request,
        &no_teams(),
        now(),
        &durations,
    )
    .await
    .unwrap();
    assert_eq!(response.key, JsonData::Null);
    assert_eq!(response.info, JsonData::Array(Vec::new()));
    assert!(source.token_reads.lock().unwrap().is_empty());
    assert_eq!(
        *source.alias_reads.lock().unwrap(),
        [vec![String::from("unknown")]]
    );
}

#[tokio::test]
async fn v2_missing_rows_empty() {
    let source = fake_source();
    let spend = fake_spend();
    let auth = caller(Some(UserRole::ProxyAdmin), Some("sk-admin"), None);
    let durations = Hours;
    let request = key_request(Some(&["sk-a"]), None);
    let response = info_v2(
        &source,
        &spend,
        &auth,
        &request,
        &no_teams(),
        now(),
        &durations,
    )
    .await
    .unwrap();
    assert_eq!(response.key, JsonData::Array(vec![text("sk-a")]));
    assert_eq!(response.info, JsonData::Array(Vec::new()));
    assert_eq!(*source.token_reads.lock().unwrap(), [vec![sha256("sk-a")]]);
}

#[tokio::test]
async fn v2_foreign_rows_filtered() {
    let source = fake_source();
    *source.tokens.lock().unwrap() = vec![
        row(r#"{"token":"hash-mine","user_id":"owner-1"}"#),
        row(r#"{"token":"hash-other","user_id":"owner-2"}"#),
    ];
    let spend = fake_spend();
    let auth = caller(
        Some(UserRole::InternalUser),
        Some("sk-caller"),
        Some("owner-1"),
    );
    let durations = Hours;
    let request = key_request(Some(&["hash-mine", "hash-other"]), None);
    let response = info_v2(
        &source,
        &spend,
        &auth,
        &request,
        &no_teams(),
        now(),
        &durations,
    )
    .await
    .unwrap();
    let entries = v2_fields(&response);
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].get("user_id"), Some(&text("owner-1")));
}

struct Unwritable;

impl serde::Serialize for Unwritable {
    fn serialize<S>(&self, _serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        Err(<S::Error as serde::ser::Error>::custom("unwritable"))
    }
}

#[test]
fn v2_null_body_422() {
    let exception = malformed_request_exception();
    assert_eq!(exception.message, "Malformed request. No keys passed in.");
    assert_eq!(exception.error_type, "internal_server_error");
    assert!(exception.param.is_none());
    assert_eq!(exception.code, "422");
}

#[test]
fn v2_dump_fallback() {
    let raw = row(r#"{"token":"hash-1","legacy_field":true}"#);
    let dumped = dump_or_row(&Unwritable, raw.clone());
    assert_eq!(dumped, raw);
    assert_eq!(dumped.get("legacy_field"), Some(&JsonData::Bool(true)));
}

#[tokio::test]
async fn v2_projection_difference() {
    let source = fake_source();
    *source.permission.lock().unwrap() = Some(json(r#"{"id":"perm-1"}"#));
    *source.live.lock().unwrap() = Some(row(r#"{"token":"hash-live","user_id":"owner-1"}"#));
    *source.tokens.lock().unwrap() = vec![row(r#"{"token":"hash-live","user_id":"owner-1"}"#)];
    let spend = fake_spend();
    let auth = caller(Some(UserRole::ProxyAdmin), Some("sk-admin"), None);
    let durations = Hours;
    let request = key_request(Some(&["hash-live"]), None);
    let v2 = info_v2(
        &source,
        &spend,
        &auth,
        &request,
        &no_teams(),
        now(),
        &durations,
    )
    .await
    .unwrap();
    let entries = v2_fields(&v2);
    assert_eq!(entries.len(), 1);
    assert!(!entries[0].contains_key("status"));
    assert!(!entries[0].contains_key("object_permission"));
    assert_eq!(
        source
            .attach_count
            .load(std::sync::atomic::Ordering::SeqCst),
        0
    );
    let get = info(
        &source,
        &spend,
        &auth,
        Some("hash-live"),
        &no_teams(),
        now(),
        &durations,
    )
    .await
    .unwrap();
    let fields = info_fields(&get);
    assert_eq!(fields.get("status"), Some(&text("active")));
    assert!(fields.contains_key("object_permission"));
    assert_eq!(
        source
            .attach_count
            .load(std::sync::atomic::Ordering::SeqCst),
        1
    );
}

#[tokio::test]
async fn v2_missing_token_omits_usage() {
    let source = fake_source();
    *source.tokens.lock().unwrap() = vec![row(
        r#"{"token":null,"user_id":"owner-1","model_max_budget":{"gpt-4":{"max_budget":10,"budget_duration":"1h"}},"budget_limits":[{"budget_duration":"1h","max_budget":10}]}"#,
    )];
    let spend = fake_spend();
    let auth = caller(Some(UserRole::ProxyAdmin), Some("sk-admin"), None);
    let durations = Hours;
    let request = key_request(Some(&["hash-null"]), None);
    let response = info_v2(
        &source,
        &spend,
        &auth,
        &request,
        &no_teams(),
        now(),
        &durations,
    )
    .await
    .unwrap();
    let entries = v2_fields(&response);
    assert_eq!(entries.len(), 1);
    assert!(!entries[0].contains_key("model_max_budget_usage"));
    assert!(!entries[0].contains_key("budget_limits_usage"));
    assert!(spend.model_hashes.lock().unwrap().is_empty());
    assert!(spend.requests.lock().unwrap().is_empty());
}
