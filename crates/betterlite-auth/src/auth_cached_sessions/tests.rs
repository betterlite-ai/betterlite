#![cfg(test)]

use std::sync::atomic::Ordering;

use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::identity_rows::end_user::Region;
use betterlite_db::key_user_writes::hash::hash_token;
use betterlite_error::proxy_enums::special_proxy_strings::UI_TEAM_ID;
use betterlite_error::proxy_error_types::ProxyErrorTypes;
use secrecy::{ExposeSecret as _, SecretString};

use crate::auth_errors::conversion::AuthFailure;
use crate::resolved_key::auth::{ParentOtelSpan, UserAPIKeyAuth};
use crate::source_auth::source_identity;
use crate::user_roles::UserRole;

use super::master::is_valid;
use super::request::CachedSessionOutcome;
use super::session::cached_session;

mod support;

use support::{
    BlobScript, CacheScript, DefaultScript, Harness, ObjectScript, RefreshScript, ResolveScript,
    TeamScript, budget_row, dependencies, end_user_row, failure, now_at, ok_token, presented,
    request, team_row, token,
};

fn plain() -> UserAPIKeyAuth {
    token(r#"{"token":"tok-user","user_id":"u1"}"#)
}

fn admin() -> UserAPIKeyAuth {
    token(r#"{"token":"tok-admin","user_role":"proxy_admin"}"#)
}

#[tokio::test]
async fn cached_admin() {
    let harness = Harness::default();
    *harness.cached.lock().unwrap() = CacheScript::Token(Box::new(token(
        r#"{"token":"tok-admin","user_id":"admin","user_role":"proxy_admin","team_id":"t1"}"#,
    )));
    *harness.object.lock().unwrap() = ObjectScript::Row(Box::new(end_user_row(
        r#"{"user_id":"e1","blocked":false,"allowed_model_region":"eu","litellm_budget_table":{"tpm_limit":7},"object_permission":{"object_permission_id":"op-e1"}}"#,
    )));
    let key = presented("sk-test-key-abcdef1234");
    let deps = dependencies(&harness);
    let span = ParentOtelSpan::Json(JsonData::String("span-1".to_owned()));
    let mut call = request(&key, None, Some("e1"), now_at("2026-06-01T12:00:00+00:00"));
    call.parent_otel_span = Some(&span);
    let outcome = cached_session(&deps, &call).await.unwrap();
    assert!(!outcome.is_master_key_valid);
    let token = outcome.token.unwrap();
    assert_eq!(token.view.end_user_id.as_deref(), Some("e1"));
    assert_eq!(token.view.end_user_tpm_limit, Some(7));
    assert_eq!(token.extra.allowed_model_region, Some(Region::Eu));
    assert!(token.extra.end_user_object_permission.is_some());
    assert!(token.extra.parent_otel_span.is_some());
    assert!(source_identity(&token).via_virtual_key);
    assert!(harness.evicted.lock().unwrap().is_empty());
    assert!(harness.team_calls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn expired_admin_401() {
    let harness = Harness::default();
    *harness.cached.lock().unwrap() = CacheScript::Token(Box::new(token(
        r#"{"token":"tok-admin","user_role":"proxy_admin","expires":"2026-06-01T11:59:59+00:00"}"#,
    )));
    let key = presented("sk-test-key-abcdef1234");
    let deps = dependencies(&harness);
    let call = request(&key, None, None, now_at("2026-06-01T12:00:00+00:00"));
    let error = failure(cached_session(&deps, &call).await);
    assert_eq!(error.error_type, ProxyErrorTypes::ExpiredKey.to_string());
    assert_eq!(error.param.as_deref(), Some("sk-...1234"));
    assert_eq!(error.code, "401");
    assert_eq!(
        error.message,
        "Authentication Error - Expired Key. Key Expiry time 2026-06-01 11:59:59+00:00 and current time 2026-06-01 12:00:00+00:00"
    );
    assert_eq!(
        *harness.evicted.lock().unwrap(),
        vec!["sk-test-key-abcdef1234".to_owned()]
    );
}

#[tokio::test]
async fn session_live_grants() {
    let harness = Harness::default();
    *harness.cached.lock().unwrap() = CacheScript::Token(Box::new(token(
        r#"{"token":"tok-session","user_id":"u1","user_role":"internal_user","is_session_token":true}"#,
    )));
    *harness.refreshed.lock().unwrap() = RefreshScript::Token(Box::new(admin()));
    let key = presented("sk-test-key-abcdef1234");
    let deps = dependencies(&harness);
    let call = request(&key, None, None, now_at("2026-06-01T12:00:00+00:00"));
    let token = ok_token(cached_session(&deps, &call).await);
    assert_eq!(token.extra.user_role, Some(UserRole::ProxyAdmin));
    assert_eq!(harness.refresh_calls.load(Ordering::Relaxed), 1);
}

// a session token whose grants were revoked between requests fails authentication before any role check
#[tokio::test]
async fn session_refresh_denied() {
    let harness = Harness::default();
    *harness.cached.lock().unwrap() = CacheScript::Token(Box::new(token(
        r#"{"token":"tok-session","user_id":"u1","is_session_token":true}"#,
    )));
    *harness.refreshed.lock().unwrap() = RefreshScript::Denial;
    let key = presented("sk-test-key-abcdef1234");
    let deps = dependencies(&harness);
    let call = request(&key, None, None, now_at("2026-06-01T12:00:00+00:00"));
    let error = failure(cached_session(&deps, &call).await);
    assert_eq!(error.error_type, ProxyErrorTypes::AuthError.to_string());
    assert_eq!(error.param.as_deref(), Some("None"));
    assert_eq!(error.code, "403");
    assert_eq!(harness.refresh_calls.load(Ordering::Relaxed), 1);
}

#[tokio::test]
async fn ui_blob_disabled() {
    let harness = Harness::default();
    *harness.blob.lock().unwrap() = BlobScript::Token(Box::new(plain()));
    let key = presented("blob-without-sk-prefix");
    let mut deps = dependencies(&harness);
    deps.ui_login = Some(false);
    let call = request(&key, None, None, now_at("2026-06-01T12:00:00+00:00"));
    let outcome = cached_session(&deps, &call).await.unwrap();
    assert!(outcome.token.is_none());
    assert!(harness.blob_calls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn team_cache_refresh() {
    let harness = Harness::default();
    *harness.cached.lock().unwrap() = CacheScript::Token(Box::new(token(
        r#"{"token":"tok-user","user_id":"u1","team_id":"t1","team_alias":"old","team_models":["old"],"last_refreshed_at":100.0}"#,
    )));
    *harness.team.lock().unwrap() = TeamScript::Row(Box::new(team_row(
        r#"{"team_id":"t1","last_refreshed_at":200.0,"team_alias":"new","models":["m1"],"blocked":true,"metadata":{"k":"v"},"object_permission_id":"op-team","object_permission":{"object_permission_id":"op-team"},"model_max_budget":{"m":3}}"#,
    )));
    let key = presented("sk-test-key-abcdef1234");
    let deps = dependencies(&harness);
    let call = request(&key, None, None, now_at("2026-06-01T12:00:00+00:00"));
    let token = ok_token(cached_session(&deps, &call).await);
    // the loop's team_alias target would be team_team_alias, so the token keeps its own copy
    assert_eq!(token.view.team_alias.as_deref(), Some("old"));
    assert_eq!(
        token.view.team_models,
        vec![JsonData::String("m1".to_owned())]
    );
    assert!(token.view.team_blocked);
    assert!(token.view.team_metadata.is_some());
    assert_eq!(
        token.view.team_object_permission_id.as_deref(),
        Some("op-team")
    );
    assert!(token.extra.team_object_permission.is_some());
    assert!(token.view.team_model_max_budget.is_some());
    assert_eq!(*harness.team_calls.lock().unwrap(), vec!["t1".to_owned()]);
}

#[tokio::test]
async fn resolved_key_skips_cache() {
    let harness = Harness::default();
    *harness.cached.lock().unwrap() = CacheScript::Token(Box::new(plain()));
    let resolved = plain();
    let key = presented("sk-test-key-abcdef1234");
    let deps = dependencies(&harness);
    let call = request(
        &key,
        Some(&resolved),
        None,
        now_at("2026-06-01T12:00:00+00:00"),
    );
    let token = ok_token(cached_session(&deps, &call).await);
    assert_eq!(token.view.token.user_id.as_deref(), Some("u1"));
    assert!(harness.cached_calls.lock().unwrap().is_empty());
    let hashed = hash_token(key.expose_secret());
    assert!(!harness.prefetch_keys.lock().unwrap().contains(&hashed));
}

#[tokio::test]
async fn prefetch_requires_db() {
    let harness = Harness::default();
    *harness.resolve.lock().unwrap() = ResolveScript::Scripted(Some("e1".to_owned()));
    let key = presented("sk-test-key-abcdef1234");
    let mut deps = dependencies(&harness);
    deps.has_database = false;
    let call = request(&key, None, Some("e1"), now_at("2026-06-01T12:00:00+00:00"));
    cached_session(&deps, &call).await.unwrap();
    assert!(harness.prefetch_keys.lock().unwrap().is_empty());
    let mut with_db = dependencies(&harness);
    with_db.has_database = true;
    cached_session(&with_db, &call).await.unwrap();
    assert!(
        harness
            .prefetch_keys
            .lock()
            .unwrap()
            .iter()
            .any(|cache_key| cache_key.contains("e1"))
    );
}

#[tokio::test]
async fn end_user_region_budget() {
    let harness = Harness::default();
    *harness.object.lock().unwrap() = ObjectScript::Row(Box::new(end_user_row(
        r#"{"user_id":"e1","blocked":false,"allowed_model_region":"us","litellm_budget_table":{"tpm_limit":5,"rpm_limit":6,"tpd_limit":7,"max_budget":2.5,"model_max_budget":{"gpt":1}}}"#,
    )));
    let key = presented("sk-test-key-abcdef1234");
    let deps = dependencies(&harness);
    let call = request(&key, None, Some("e1"), now_at("2026-06-01T12:00:00+00:00"));
    let outcome = cached_session(&deps, &call).await.unwrap();
    let params = outcome.end_user_params;
    assert_eq!(params.end_user_id.as_deref(), Some("e1"));
    assert_eq!(params.end_user_tpm_limit, Some(5));
    assert_eq!(params.end_user_rpm_limit, Some(6));
    assert_eq!(params.end_user_tpd_limit, Some(7));
    assert_eq!(params.allowed_model_region, Some(Region::Us));
    assert!(params.end_user_max_budget.is_some());
    assert!(params.end_user_model_max_budget.is_some());
}

#[tokio::test]
async fn absent_end_user_default_budget() {
    let harness = Harness::default();
    *harness.default_budget.lock().unwrap() =
        DefaultScript::Row(Box::new(budget_row(r#"{"budget_id":"b1","tpm_limit":9}"#)));
    let key = presented("sk-test-key-abcdef1234");
    let mut deps = dependencies(&harness);
    deps.max_end_user_budget_id = Some("b1");
    let call = request(&key, None, Some("e1"), now_at("2026-06-01T12:00:00+00:00"));
    let outcome = cached_session(&deps, &call).await.unwrap();
    assert_eq!(outcome.end_user_params.end_user_tpm_limit, Some(9));
    assert_eq!(harness.default_calls.load(Ordering::Relaxed), 1);
    let quiet = Harness::default();
    let mut quiet_deps = dependencies(&quiet);
    quiet_deps.max_end_user_budget_id = None;
    cached_session(&quiet_deps, &call).await.unwrap();
    assert_eq!(quiet.default_calls.load(Ordering::Relaxed), 0);
}

#[tokio::test]
async fn end_user_budget_429() {
    let harness = Harness::default();
    *harness.object.lock().unwrap() = ObjectScript::Budget;
    let key = presented("sk-test-key-abcdef1234");
    let deps = dependencies(&harness);
    let call = request(&key, None, Some("e1"), now_at("2026-06-01T12:00:00+00:00"));
    let error = failure(cached_session(&deps, &call).await);
    assert_eq!(
        error.error_type,
        ProxyErrorTypes::BudgetExceeded.to_string()
    );
    assert_eq!(error.param, None);
    assert_eq!(error.code, "429");
    assert_eq!(error.message, "budget gone");
}

#[tokio::test]
async fn end_user_failure_keeps_id() {
    let harness = Harness::default();
    *harness.object.lock().unwrap() = ObjectScript::Lookup;
    let key = presented("sk-test-key-abcdef1234");
    let mut deps = dependencies(&harness);
    deps.max_end_user_budget_id = Some("b1");
    let call = request(&key, None, Some("e1"), now_at("2026-06-01T12:00:00+00:00"));
    let outcome = cached_session(&deps, &call).await.unwrap();
    assert_eq!(outcome.end_user_params.end_user_id.as_deref(), Some("e1"));
    assert!(outcome.token.is_none());
    assert_eq!(harness.default_calls.load(Ordering::Relaxed), 0);
}

// resolve_and_validate_end_user_id sits outside the enrichment try, so its failure rejects the request
#[tokio::test]
async fn resolve_failure_reaches_handler() {
    let harness = Harness::default();
    harness.resolve_fails.store(true, Ordering::Relaxed);
    let key = presented("sk-test-key-abcdef1234");
    let deps = dependencies(&harness);
    let call = request(&key, None, Some("e1"), now_at("2026-06-01T12:00:00+00:00"));
    let error = failure(cached_session(&deps, &call).await);
    assert_eq!(error.error_type, ProxyErrorTypes::AuthError.to_string());
    assert_eq!(error.param.as_deref(), Some("None"));
    assert_eq!(error.code, "401");
    assert_eq!(
        *harness.resolve_calls.lock().unwrap(),
        vec![Some("e1".to_owned())]
    );
    assert!(harness.cached_calls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn cache_error_blob_fallback() {
    let harness = Harness::default();
    *harness.cached.lock().unwrap() = CacheScript::Failure;
    *harness.blob.lock().unwrap() = BlobScript::Token(Box::new(plain()));
    let key = presented("blob-without-sk-prefix");
    let deps = dependencies(&harness);
    let call = request(&key, None, None, now_at("2026-06-01T12:00:00+00:00"));
    let token = ok_token(cached_session(&deps, &call).await);
    assert!(!source_identity(&token).via_virtual_key);
    assert_eq!(harness.blob_calls.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn cache_restores_provenance() {
    let harness = Harness::default();
    *harness.cached.lock().unwrap() = CacheScript::Token(Box::new(plain()));
    *harness.blob.lock().unwrap() = BlobScript::Failure;
    let key = presented("blob-without-sk-prefix");
    let deps = dependencies(&harness);
    let call = request(&key, None, None, now_at("2026-06-01T12:00:00+00:00"));
    let token = ok_token(cached_session(&deps, &call).await);
    assert!(source_identity(&token).via_virtual_key);
    assert!(harness.blob_calls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn blob_unmarked() {
    let harness = Harness::default();
    *harness.blob.lock().unwrap() = BlobScript::Token(Box::new(plain()));
    let key = presented("blob-without-sk-prefix");
    let deps = dependencies(&harness);
    let call = request(&key, None, None, now_at("2026-06-01T12:00:00+00:00"));
    let token = ok_token(cached_session(&deps, &call).await);
    assert!(!source_identity(&token).via_virtual_key);
}

#[tokio::test]
async fn sk_prefix_skips_blob() {
    let harness = Harness::default();
    *harness.blob.lock().unwrap() = BlobScript::Token(Box::new(plain()));
    let key = presented("sk-blob-like-token");
    let deps = dependencies(&harness);
    let call = request(&key, None, None, now_at("2026-06-01T12:00:00+00:00"));
    let outcome = cached_session(&deps, &call).await.unwrap();
    assert!(outcome.token.is_none());
    assert!(harness.blob_calls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn blob_error_401() {
    let harness = Harness::default();
    *harness.blob.lock().unwrap() = BlobScript::Failure;
    let key = presented("not-a-decryptable-blob");
    let deps = dependencies(&harness);
    let call = request(&key, None, None, now_at("2026-06-01T12:00:00+00:00"));
    let error = failure(cached_session(&deps, &call).await);
    assert_eq!(error.error_type, ProxyErrorTypes::AuthError.to_string());
    assert_eq!(error.param.as_deref(), Some("None"));
    assert_eq!(error.code, "401");
    assert!(
        error
            .message
            .starts_with("Authentication Error, Invalid hash key. Error:")
    );
    assert!(!error.message.contains("not-a-decryptable-blob"));
}

#[tokio::test]
async fn session_without_db_no_refresh() {
    let harness = Harness::default();
    *harness.cached.lock().unwrap() = CacheScript::Token(Box::new(token(
        r#"{"token":"tok-session","user_id":"u1","is_session_token":true}"#,
    )));
    let key = presented("sk-test-key-abcdef1234");
    let mut deps = dependencies(&harness);
    deps.has_database = false;
    let call = request(&key, None, None, now_at("2026-06-01T12:00:00+00:00"));
    let token = ok_token(cached_session(&deps, &call).await);
    assert!(token.extra.is_session_token);
    assert_eq!(harness.refresh_calls.load(Ordering::Relaxed), 0);
}

#[tokio::test]
async fn refreshed_role_before_admin() {
    let harness = Harness::default();
    *harness.cached.lock().unwrap() = CacheScript::Token(Box::new(token(
        r#"{"token":"tok-session","user_id":"u1","user_role":"internal_user","is_session_token":true}"#,
    )));
    *harness.refreshed.lock().unwrap() = RefreshScript::Token(Box::new(token(
        r#"{"token":"tok-admin","user_role":"proxy_admin","expires":"2000-01-01T00:00:00+00:00"}"#,
    )));
    let key = presented("sk-test-key-abcdef1234");
    let deps = dependencies(&harness);
    let call = request(&key, None, None, now_at("2026-06-01T12:00:00+00:00"));
    let error = failure(cached_session(&deps, &call).await);
    assert_eq!(error.error_type, ProxyErrorTypes::ExpiredKey.to_string());
    assert_eq!(harness.refresh_calls.load(Ordering::Relaxed), 1);
}

async fn admin_result(expires: Option<&str>) -> Result<CachedSessionOutcome, Box<AuthFailure>> {
    let harness = Harness::default();
    let fields = expires.map_or_else(
        || r#"{"token":"tok-admin","user_role":"proxy_admin"}"#.to_owned(),
        |text| format!(r#"{{"token":"tok-admin","user_role":"proxy_admin","expires":"{text}"}}"#),
    );
    *harness.cached.lock().unwrap() = CacheScript::Token(Box::new(token(&fields)));
    let key = presented("sk-test-key-abcdef1234");
    let deps = dependencies(&harness);
    let call = request(&key, None, None, now_at("2026-06-01T12:00:00+00:00"));
    cached_session(&deps, &call).await
}

#[tokio::test]
async fn admin_naive_utc() {
    let token = ok_token(admin_result(Some("2026-06-01T12:00:00")).await);
    assert_eq!(token.extra.user_role, Some(UserRole::ProxyAdmin));
    let error = failure(admin_result(Some("2026-06-01T11:59:59")).await);
    assert_eq!(error.code, "401");
    assert!(error.message.contains("2026-06-01 11:59:59+00:00"));
}

#[tokio::test]
async fn admin_expiry_equal_now() {
    let token = ok_token(admin_result(Some("2026-06-01T12:00:00+00:00")).await);
    assert_eq!(token.extra.user_role, Some(UserRole::ProxyAdmin));
}

#[tokio::test]
async fn admin_no_expiry() {
    let harness = Harness::default();
    *harness.cached.lock().unwrap() = CacheScript::Token(Box::new(admin()));
    let key = presented("sk-test-key-abcdef1234");
    let deps = dependencies(&harness);
    let call = request(&key, None, None, now_at("2026-06-01T12:00:00+00:00"));
    let token = ok_token(cached_session(&deps, &call).await);
    assert_eq!(token.extra.user_role, Some(UserRole::ProxyAdmin));
    assert!(harness.evicted.lock().unwrap().is_empty());
}

async fn abbreviation_for(key: &SecretString, minimum_custom_key_length: i64) -> String {
    let harness = Harness::default();
    *harness.cached.lock().unwrap() = CacheScript::Token(Box::new(token(
        r#"{"token":"tok-admin","user_role":"proxy_admin","expires":"2000-01-01T00:00:00+00:00"}"#,
    )));
    let mut deps = dependencies(&harness);
    deps.minimum_custom_key_length = minimum_custom_key_length;
    let call = request(key, None, None, now_at("2026-06-01T12:00:00+00:00"));
    let error = failure(cached_session(&deps, &call).await);
    error.param.unwrap_or_default()
}

#[tokio::test]
async fn expiry_param_abbreviation() {
    assert_eq!(
        abbreviation_for(&presented("short-key"), 16).await,
        "sk-..."
    );
    assert_eq!(
        abbreviation_for(&presented("sk-0123456789abcdef"), 16).await,
        "sk-...cdef"
    );
}

#[tokio::test]
async fn expiry_param_configured_minimum() {
    // 17 characters clear the default minimum of 16 but fall below a configured minimum of 20
    assert_eq!(
        abbreviation_for(&presented("sk-0123456789abcd"), 20).await,
        "sk-..."
    );
}

#[tokio::test]
async fn invalid_admin_expiry() {
    let harness = Harness::default();
    *harness.cached.lock().unwrap() = CacheScript::Token(Box::new(token(
        r#"{"token":"tok-admin","user_role":"proxy_admin","expires":"not-a-date"}"#,
    )));
    let key = presented("sk-test-key-abcdef1234");
    let deps = dependencies(&harness);
    let call = request(&key, None, None, now_at("2026-06-01T12:00:00+00:00"));
    let error = failure(cached_session(&deps, &call).await);
    assert_eq!(
        error.message,
        "Authentication Error, Invalid isoformat string: 'not-a-date'"
    );
    assert_eq!(error.param.as_deref(), Some("None"));
    assert_eq!(error.code, "401");
    assert!(harness.evicted.lock().unwrap().is_empty());
}

#[tokio::test]
async fn admin_end_user_permissions() {
    let harness = Harness::default();
    *harness.cached.lock().unwrap() = CacheScript::Token(Box::new(token(
        r#"{"token":"tok-admin","user_role":"proxy_admin","end_user_object_permission":{"object_permission_id":"token-op"}}"#,
    )));
    *harness.object.lock().unwrap() = ObjectScript::Row(Box::new(end_user_row(
        r#"{"user_id":"e1","blocked":false,"object_permission":{"object_permission_id":"row-op"}}"#,
    )));
    let key = presented("sk-test-key-abcdef1234");
    let deps = dependencies(&harness);
    let call = request(&key, None, Some("e1"), now_at("2026-06-01T12:00:00+00:00"));
    let resolved = ok_token(cached_session(&deps, &call).await);
    let permission = resolved.extra.end_user_object_permission.unwrap();
    assert_eq!(permission.object_permission_id, "row-op");
    *harness.cached.lock().unwrap() = CacheScript::Token(Box::new(token(
        r#"{"token":"tok-admin","user_role":"proxy_admin","end_user_object_permission":{"object_permission_id":"token-op"}}"#,
    )));
    let token_call = request(&key, None, None, now_at("2026-06-01T12:00:00+00:00"));
    let token_resolved = ok_token(cached_session(&deps, &token_call).await);
    let token_permission = token_resolved.extra.end_user_object_permission.unwrap();
    assert_eq!(token_permission.object_permission_id, "token-op");
}

#[tokio::test]
async fn admin_returns_before_team() {
    let harness = Harness::default();
    *harness.cached.lock().unwrap() = CacheScript::Token(Box::new(token(
        r#"{"token":"tok-admin","user_role":"proxy_admin","team_id":"t1"}"#,
    )));
    let key = presented("sk-test-key-abcdef1234");
    let mut deps = dependencies(&harness);
    deps.master_key = Some(&key);
    let call = request(&key, None, None, now_at("2026-06-01T12:00:00+00:00"));
    let outcome = cached_session(&deps, &call).await.unwrap();
    assert!(!outcome.is_master_key_valid);
    assert!(harness.team_calls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn dashboard_team_skipped() {
    let harness = Harness::default();
    *harness.cached.lock().unwrap() = CacheScript::Token(Box::new(token(
        r#"{"token":"tok-user","team_id":"litellm-dashboard"}"#,
    )));
    *harness.team.lock().unwrap() = TeamScript::Error;
    let key = presented("sk-test-key-abcdef1234");
    let deps = dependencies(&harness);
    let call = request(&key, None, None, now_at("2026-06-01T12:00:00+00:00"));
    cached_session(&deps, &call).await.unwrap();
    assert!(harness.team_calls.lock().unwrap().is_empty());
    assert_eq!(UI_TEAM_ID, "litellm-dashboard");
}

// models is a field the refresh copies, so the outcome shows whether the row was applied
async fn refreshed_models(token_stamp: Option<f64>, team_stamp: Option<f64>) -> Vec<JsonData> {
    let harness = Harness::default();
    let token_fields = token_stamp.map_or_else(
        || r#"{"token":"tok-user","team_id":"t1","team_models":["old"]}"#.to_owned(),
        |stamp| {
            format!(
                r#"{{"token":"tok-user","team_id":"t1","team_models":["old"],"last_refreshed_at":{stamp}}}"#
            )
        },
    );
    *harness.cached.lock().unwrap() = CacheScript::Token(Box::new(token(&token_fields)));
    let team_fields = team_stamp.map_or_else(
        || r#"{"team_id":"t1","models":["new"]}"#.to_owned(),
        |stamp| format!(r#"{{"team_id":"t1","models":["new"],"last_refreshed_at":{stamp}}}"#),
    );
    *harness.team.lock().unwrap() = TeamScript::Row(Box::new(team_row(&team_fields)));
    let key = presented("sk-test-key-abcdef1234");
    let deps = dependencies(&harness);
    let call = request(&key, None, None, now_at("2026-06-01T12:00:00+00:00"));
    let token = ok_token(cached_session(&deps, &call).await);
    token.view.team_models
}

#[tokio::test]
async fn team_refresh_timestamp_matrix() {
    let old = vec![JsonData::String("old".to_owned())];
    let new = vec![JsonData::String("new".to_owned())];
    assert_eq!(refreshed_models(None, Some(200.0_f64)).await, old);
    assert_eq!(refreshed_models(Some(100.0_f64), None).await, old);
    assert_eq!(refreshed_models(Some(100.0_f64), Some(99.0_f64)).await, old);
    assert_eq!(
        refreshed_models(Some(100.0_f64), Some(100.0_f64)).await,
        old
    );
    assert_eq!(
        refreshed_models(Some(100.0_f64), Some(101.0_f64)).await,
        new
    );
}

// equal fractional stamps are equal floats: an exact decimal reading would call this team newer
#[tokio::test]
async fn team_refresh_fractional_equality() {
    let stamp = 1_712_345_678.123_456_7_f64;
    assert_eq!(
        refreshed_models(Some(stamp), Some(stamp)).await,
        vec![JsonData::String("old".to_owned())]
    );
}

#[tokio::test]
async fn team_prefix_fields_only() {
    let harness = Harness::default();
    *harness.cached.lock().unwrap() = CacheScript::Token(Box::new(token(
        r#"{"token":"tok-user","team_id":"t1","team_alias":"old","team_member":{"user_id":"m1","role":"user"},"team_model_aliases":{"a":"b"},"last_refreshed_at":1.0}"#,
    )));
    *harness.team.lock().unwrap() = TeamScript::Row(Box::new(team_row(
        r#"{"team_id":"changed","last_refreshed_at":2.0,"team_alias":"new","organization_id":"org","members":["x"]}"#,
    )));
    let key = presented("sk-test-key-abcdef1234");
    let deps = dependencies(&harness);
    let call = request(&key, None, None, now_at("2026-06-01T12:00:00+00:00"));
    let token = ok_token(cached_session(&deps, &call).await);
    assert_eq!(token.view.token.team_id.as_deref(), Some("t1"));
    assert_eq!(token.view.team_alias.as_deref(), Some("old"));
    assert!(token.view.team_member.is_some());
    let aliases = token.view.team_model_aliases.unwrap();
    assert_eq!(aliases.0.get("a"), Some(&JsonData::String("b".to_owned())));
}

// a field the token declares is overwritten even when the newer row holds no value for it
#[tokio::test]
async fn team_null_fields_overwrite() {
    let harness = Harness::default();
    *harness.cached.lock().unwrap() = CacheScript::Token(Box::new(token(
        r#"{"token":"tok-user","team_id":"t1","team_spend":5.0,"team_tpm_limit":3,"last_refreshed_at":1.0}"#,
    )));
    *harness.team.lock().unwrap() = TeamScript::Row(Box::new(team_row(
        r#"{"team_id":"t1","last_refreshed_at":2.0}"#,
    )));
    let key = presented("sk-test-key-abcdef1234");
    let deps = dependencies(&harness);
    let call = request(&key, None, None, now_at("2026-06-01T12:00:00+00:00"));
    let refreshed = ok_token(cached_session(&deps, &call).await);
    assert_eq!(refreshed.view.team_spend, None);
    assert_eq!(refreshed.view.team_tpm_limit, None);
}

#[tokio::test]
async fn team_refresh_error_dropped() {
    let harness = Harness::default();
    *harness.cached.lock().unwrap() = CacheScript::Token(Box::new(token(
        r#"{"token":"tok-user","team_id":"t1","team_alias":"old","last_refreshed_at":1.0}"#,
    )));
    *harness.team.lock().unwrap() = TeamScript::Error;
    let key = presented("sk-test-key-abcdef1234");
    let deps = dependencies(&harness);
    let call = request(&key, None, None, now_at("2026-06-01T12:00:00+00:00"));
    let token = ok_token(cached_session(&deps, &call).await);
    assert_eq!(token.view.team_alias.as_deref(), Some("old"));
    assert_eq!(*harness.team_calls.lock().unwrap(), vec!["t1".to_owned()]);
}

#[tokio::test]
async fn master_comparison_failure_false() {
    let key = presented("sk-master-0123456789");
    let other = presented("sk-master-9999999999");
    assert!(is_valid(&key, Some(&key)));
    assert!(!is_valid(&key, Some(&other)));
    assert!(!is_valid(&key, None));
    let harness = Harness::default();
    *harness.cached.lock().unwrap() = CacheScript::Token(Box::new(plain()));
    let mut deps = dependencies(&harness);
    deps.master_key = Some(&other);
    let call = request(&key, None, None, now_at("2026-06-01T12:00:00+00:00"));
    let outcome = cached_session(&deps, &call).await.unwrap();
    assert!(!outcome.is_master_key_valid);
    *harness.cached.lock().unwrap() = CacheScript::Token(Box::new(plain()));
    let mut matching_deps = dependencies(&harness);
    matching_deps.master_key = Some(&key);
    let matching_outcome = cached_session(&matching_deps, &call).await.unwrap();
    assert!(matching_outcome.is_master_key_valid);
}
