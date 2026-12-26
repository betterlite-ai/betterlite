use std::slice::from_ref;
use std::sync::atomic::Ordering;

use betterlite_auth::user_roles::UserRole;
use betterlite_db::budget_permission_rows::JsonData;
use rstest::rstest;

use super::super::info::{KeyInfoError, info, not_found_exception};
use super::super::source::KeyInfoSourceError;
use super::support::{
    FakeSource, FakeSpend, Hours, PERMISSION_DUMP, caller, context, info_fields, json, key_team,
    no_teams, now, row, sha256, text,
};

#[tokio::test]
async fn info_default_key() {
    let source = FakeSource::default();
    let hashed = sha256("sk-caller");
    *source.live.lock().unwrap() = Some(row(&format!(
        r#"{{"token":"{hashed}","user_id":"owner-1"}}"#
    )));
    let spend = FakeSpend::default();
    let auth = caller(
        Some(UserRole::InternalUser),
        Some("sk-caller"),
        Some("owner-1"),
    );
    let durations = Hours;
    let response = info(
        &source,
        &spend,
        &auth,
        None,
        &context(&no_teams(), now(), &durations),
    )
    .await
    .unwrap();
    assert_eq!(*source.live_reads.lock().unwrap(), from_ref(&hashed));
    assert_eq!(response.key, text(&hashed));
    let info = info_fields(&response);
    assert!(!info.contains_key("token"));
    assert_eq!(info.get("status"), Some(&text("active")));
    assert_eq!(info.get("user_id"), Some(&text("owner-1")));
    assert_eq!(info.get("organization_id"), Some(&JsonData::Null));
    assert_eq!(info.get("jwt_key_mappings"), Some(&JsonData::Null));
    assert_eq!(info.get("policies"), Some(&json("[]")));
    assert!(source.deleted_reads.lock().unwrap().is_empty());
}

#[tokio::test]
async fn info_live_token_relations() {
    let source = FakeSource::default();
    *source.live.lock().unwrap() = Some(row(
        r#"{"token":"hash-live","key_alias":"ops","organization_id":"org-1",
            "policies":["audit"],"litellm_budget_table":{"max_budget":12.5},
            "metadata":"{\"description\":\"daily\"}",
            "jwt_key_mappings":[{"claim_value":"private"}]}"#,
    ));
    let spend = FakeSpend::default();
    let auth = caller(Some(UserRole::ProxyAdmin), Some("sk-admin"), None);
    let response = info(
        &source,
        &spend,
        &auth,
        Some("hash-live"),
        &context(&no_teams(), now(), &Hours),
    )
    .await
    .unwrap();
    let fields = info_fields(&response);
    assert_eq!(fields.get("jwt_key_mappings"), Some(&JsonData::Null));
    assert_eq!(
        fields.get("litellm_organization_table"),
        Some(&JsonData::Null)
    );
    assert_eq!(fields.get("litellm_project_table"), Some(&JsonData::Null));
    assert_eq!(fields.get("organization_id"), Some(&text("org-1")));
    assert_eq!(fields.get("policies"), Some(&json(r#"["audit"]"#)));
    assert_eq!(
        fields.get("metadata"),
        Some(&json(r#"{"description":"daily"}"#))
    );
    assert_eq!(
        fields.get("litellm_budget_table"),
        Some(&json(r#"{"max_budget":12.5}"#))
    );
    assert!(!fields.contains_key("org_id"));
    assert!(!fields.contains_key("token"));
}

#[tokio::test]
async fn info_malformed_token_json() {
    let source = FakeSource::default();
    *source.live.lock().unwrap() = Some(row(r#"{"token":"hash-live","metadata":"{"}"#));
    let spend = FakeSpend::default();
    let auth = caller(Some(UserRole::ProxyAdmin), Some("sk-admin"), None);
    let error = info(
        &source,
        &spend,
        &auth,
        Some("hash-live"),
        &context(&no_teams(), now(), &Hours),
    )
    .await
    .unwrap_err();
    assert!(matches!(
        error,
        KeyInfoError::Source(KeyInfoSourceError::Token(_))
    ));
    assert_eq!(source.attach_count.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn info_empty_key() {
    let source = FakeSource::default();
    let hashed = sha256("sk-caller");
    *source.live.lock().unwrap() = Some(row(&format!(
        r#"{{"token":"{hashed}","user_id":"owner-1"}}"#
    )));
    let spend = FakeSpend::default();
    let auth = caller(
        Some(UserRole::InternalUser),
        Some("sk-caller"),
        Some("owner-1"),
    );
    let durations = Hours;
    let response = info(
        &source,
        &spend,
        &auth,
        Some(""),
        &context(&no_teams(), now(), &durations),
    )
    .await
    .unwrap();
    assert_eq!(*source.live_reads.lock().unwrap(), from_ref(&hashed));
    assert_eq!(response.key, text(&hashed));
}

#[rstest]
#[case::raw_sk("sk-target", sha256("sk-target"))]
#[case::stored_hash(&sha256("sk-target"), sha256("sk-target"))]
#[case::opaque("opaque-token", String::from("opaque-token"))]
#[tokio::test]
async fn info_prefix_normalization(#[case] query: &str, #[case] expected_hash: String) {
    let source = FakeSource::default();
    *source.live.lock().unwrap() = Some(row(&format!(
        r#"{{"token":"{expected_hash}","user_id":"owner-1"}}"#
    )));
    let spend = FakeSpend::default();
    let auth = caller(Some(UserRole::ProxyAdmin), Some("sk-admin"), None);
    let durations = Hours;
    let response = info(
        &source,
        &spend,
        &auth,
        Some(query),
        &context(&no_teams(), now(), &durations),
    )
    .await
    .unwrap();
    assert_eq!(*source.live_reads.lock().unwrap(), [expected_hash]);
    assert_eq!(response.key, text(query));
}

#[tokio::test]
async fn info_latest_archive() {
    let source = FakeSource::default();
    let hashed = sha256("sk-gone");
    *source.deleted.lock().unwrap() = Some(row(&format!(
        r#"{{"token":"{hashed}","user_id":"owner-1","deleted_at":"2026-01-01T00:00:00Z","deleted_by":"admin-1"}}"#
    )));
    let spend = FakeSpend::default();
    let auth = caller(
        Some(UserRole::InternalUser),
        Some("sk-gone"),
        Some("owner-1"),
    );
    let durations = Hours;
    let response = info(
        &source,
        &spend,
        &auth,
        None,
        &context(&no_teams(), now(), &durations),
    )
    .await
    .unwrap();
    assert_eq!(
        *source.deleted_reads.lock().unwrap(),
        [Some(hashed.clone())]
    );
    let info = info_fields(&response);
    assert_eq!(info.get("status"), Some(&text("deleted")));
    assert_eq!(info.get("deleted_by"), Some(&text("admin-1")));
    assert!(!info.contains_key("jwt_key_mappings"));
    assert!(!info.contains_key("token"));
}

#[tokio::test]
async fn info_live_precedes_archive() {
    let source = FakeSource::default();
    let hashed = sha256("sk-live");
    *source.live.lock().unwrap() = Some(row(&format!(
        r#"{{"token":"{hashed}","user_id":"owner-1"}}"#
    )));
    *source.deleted.lock().unwrap() = Some(row(&format!(
        r#"{{"token":"{hashed}","user_id":"owner-1","deleted_at":"2026-01-01T00:00:00Z"}}"#
    )));
    let spend = FakeSpend::default();
    let auth = caller(
        Some(UserRole::InternalUser),
        Some("sk-live"),
        Some("owner-1"),
    );
    let durations = Hours;
    let response = info(
        &source,
        &spend,
        &auth,
        None,
        &context(&no_teams(), now(), &durations),
    )
    .await
    .unwrap();
    assert!(source.deleted_reads.lock().unwrap().is_empty());
    assert_eq!(info_fields(&response).get("status"), Some(&text("active")));
}

#[rstest]
#[case::active(None, Some("2030-01-01T00:00:00Z"), "active")]
#[case::expired(None, Some("2020-01-01T00:00:00Z"), "expired")]
#[case::revoked(Some(true), Some("2020-01-01T00:00:00Z"), "revoked")]
#[tokio::test]
async fn info_status_and_permission(
    #[case] blocked: Option<bool>,
    #[case] expires: Option<&str>,
    #[case] expected: &str,
) {
    let source = FakeSource::default();
    *source.permission.lock().unwrap() = Some(json(r#"{"id":"perm-1"}"#));
    let hashed = sha256("sk-live");
    let blocked_text = blocked.map_or_else(|| String::from("null"), |value| value.to_string());
    let expires_text = expires.map_or_else(|| String::from("null"), |value| format!("\"{value}\""));
    *source.live.lock().unwrap() = Some(row(&format!(
        r#"{{"token":"{hashed}","user_id":"owner-1","blocked":{blocked_text},"expires":{expires_text}}}"#
    )));
    let spend = FakeSpend::default();
    let auth = caller(
        Some(UserRole::InternalUser),
        Some("sk-live"),
        Some("owner-1"),
    );
    let durations = Hours;
    let response = info(
        &source,
        &spend,
        &auth,
        None,
        &context(&no_teams(), now(), &durations),
    )
    .await
    .unwrap();
    let info = info_fields(&response);
    assert_eq!(info.get("status"), Some(&text(expected)));
    assert_eq!(info.get("object_permission"), Some(&json(PERMISSION_DUMP)));
    assert_eq!(source.attach_count.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn info_request_key_echo() {
    let source = FakeSource::default();
    let hashed = sha256("sk-target");
    *source.live.lock().unwrap() = Some(row(&format!(
        r#"{{"token":"{hashed}","user_id":"owner-1"}}"#
    )));
    let spend = FakeSpend::default();
    let auth = caller(Some(UserRole::ProxyAdmin), Some("sk-admin"), None);
    let durations = Hours;
    let response = info(
        &source,
        &spend,
        &auth,
        Some("sk-target"),
        &context(&no_teams(), now(), &durations),
    )
    .await
    .unwrap();
    assert_eq!(response.key, text("sk-target"));
    assert_eq!(*source.live_reads.lock().unwrap(), [hashed]);
}

#[rstest]
#[case::admin(UserRole::ProxyAdmin)]
#[case::viewer(UserRole::ProxyAdminViewer)]
#[tokio::test]
async fn info_admin_viewer(#[case] role: UserRole) {
    let source = FakeSource::default();
    *source.live.lock().unwrap() = Some(row(
        r#"{"token":"hash-other","user_id":"owner-1","team_id":"team-1"}"#,
    ));
    let spend = FakeSpend::default();
    let auth = caller(Some(role), Some("sk-admin"), Some("admin-user"));
    let durations = Hours;
    let response = info(
        &source,
        &spend,
        &auth,
        Some("hash-other"),
        &context(&no_teams(), now(), &durations),
    )
    .await
    .unwrap();
    assert_eq!(response.key, text("hash-other"));
}

#[tokio::test]
async fn info_exact_key() {
    let source = FakeSource::default();
    let hashed = sha256("sk-caller");
    *source.live.lock().unwrap() = Some(row(&format!(
        r#"{{"token":"{hashed}","user_id":"owner-1"}}"#
    )));
    let spend = FakeSpend::default();
    let auth = caller(
        Some(UserRole::InternalUser),
        Some("sk-caller"),
        Some("outsider"),
    );
    let durations = Hours;
    info(
        &source,
        &spend,
        &auth,
        None,
        &context(&no_teams(), now(), &durations),
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn info_same_owner() {
    let source = FakeSource::default();
    *source.live.lock().unwrap() = Some(row(r#"{"token":"hash-owned","user_id":"owner-1"}"#));
    let spend = FakeSpend::default();
    let auth = caller(
        Some(UserRole::InternalUser),
        Some("sk-outsider"),
        Some("owner-1"),
    );
    let durations = Hours;
    info(
        &source,
        &spend,
        &auth,
        Some("hash-owned"),
        &context(&no_teams(), now(), &durations),
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn info_null_owner_equality() {
    let source = FakeSource::default();
    *source.live.lock().unwrap() = Some(row(r#"{"token":"hash-keyless","user_id":null}"#));
    let spend = FakeSpend::default();
    let auth = caller(Some(UserRole::InternalUser), Some("sk-outsider"), None);
    let durations = Hours;
    info(
        &source,
        &spend,
        &auth,
        Some("hash-keyless"),
        &context(&no_teams(), now(), &durations),
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn info_team_member() {
    let source = FakeSource::default();
    *source.live.lock().unwrap() = Some(row(
        r#"{"token":"hash-team","user_id":"owner-1","team_id":"team-1"}"#,
    ));
    let spend = FakeSpend::default();
    let auth = caller(
        Some(UserRole::InternalUser),
        Some("sk-member"),
        Some("member-1"),
    );
    let durations = Hours;
    info(
        &source,
        &spend,
        &auth,
        Some("hash-team"),
        &context(&key_team(), now(), &durations),
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn info_unrelated_denied() {
    let source = FakeSource::default();
    *source.live.lock().unwrap() = Some(row(r#"{"token":"hash-personal","user_id":"owner-1"}"#));
    let spend = FakeSpend::default();
    let auth = caller(
        Some(UserRole::InternalUser),
        Some("sk-outsider"),
        Some("outsider"),
    );
    let durations = Hours;
    let error = info(
        &source,
        &spend,
        &auth,
        Some("hash-personal"),
        &context(&no_teams(), now(), &durations),
    )
    .await
    .unwrap_err();
    assert_eq!(
        error.to_string(),
        "You are not allowed to access this key's info. Your role=internal_user"
    );
    assert!(matches!(error, KeyInfoError::Forbidden { .. }));
}

#[tokio::test]
async fn info_missing_error_shape() {
    let source = FakeSource::default();
    let spend = FakeSpend::default();
    let auth = caller(Some(UserRole::ProxyAdmin), Some("sk-admin"), None);
    let durations = Hours;
    let error = info(
        &source,
        &spend,
        &auth,
        Some("hash-missing"),
        &context(&no_teams(), now(), &durations),
    )
    .await
    .unwrap_err();
    assert!(matches!(error, KeyInfoError::NotFound));
    assert_eq!(error.to_string(), "Key not found in database");
    let exception = not_found_exception();
    assert_eq!(exception.message, "Key not found in database");
    assert_eq!(exception.error_type, "not_found_error");
    assert_eq!(exception.param.as_deref(), Some("key"));
    assert_eq!(exception.code, "404");
}

#[tokio::test]
async fn info_database_error_shape() {
    let source = FakeSource::default();
    source.fail.store(true, Ordering::SeqCst);
    let spend = FakeSpend::default();
    let auth = caller(Some(UserRole::ProxyAdmin), Some("sk-admin"), None);
    let durations = Hours;
    let error = info(
        &source,
        &spend,
        &auth,
        Some("hash-broken"),
        &context(&no_teams(), now(), &durations),
    )
    .await
    .unwrap_err();
    assert!(matches!(error, KeyInfoError::Source(_)));
    assert_eq!(error.to_string(), "the key lookup failed");
}
