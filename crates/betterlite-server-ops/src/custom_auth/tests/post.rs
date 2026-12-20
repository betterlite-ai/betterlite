use std::collections::BTreeMap;

use betterlite_auth::auth_errors::conversion::AuthFailure;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::identity_rows::Payload;
use betterlite_db::identity_rows::end_user::LiteLLMEndUserTable;
use betterlite_error::error::{ErrorClass, ErrorContext};
use betterlite_models::model_registration::JsonObject;
use rstest::rstest;

use super::rig::{LookupFault, Rig, exceeded_details};
use super::{CHAT_ROUTE, now, seen, wire};
use crate::custom_auth::post::{PostChecks, run_post_custom_checks};
use crate::custom_auth::token::PostToken;

fn budget_failure(status_code: u16) -> AuthFailure {
    AuthFailure::BudgetExceeded {
        message: "budget reached".to_owned(),
        status_code: Some(status_code),
        llm_provider: String::new(),
    }
}

fn principal(fields: &str) -> UserAPIKeyAuth {
    let parsed: BTreeMap<String, JsonData> = serde_json::from_str(fields).unwrap();
    UserAPIKeyAuth::construct(AuthInput::Dict(parsed)).unwrap()
}

fn token_field(checked: &UserAPIKeyAuth, name: &str) -> JsonData {
    let encoded = serde_json::to_value(checked).unwrap();
    let JsonData::Object(fields) = serde_json::from_value(encoded).unwrap() else {
        panic!("a token serializes to an object");
    };
    fields.get(name).cloned().unwrap_or(JsonData::Null)
}

fn checks(run_common_checks: bool) -> PostChecks<'static> {
    PostChecks {
        run_common_checks,
        has_router: true,
        minimum_custom_key_length: 16,
        max_end_user_budget_id: None,
        now: now(),
    }
}

fn end_user_row() -> LiteLLMEndUserTable {
    serde_json::from_str(
        r#"{"user_id":"eu-1","blocked":false,"spend":2.0,"litellm_budget_table":{"max_budget":10.0}}"#,
    )
    .unwrap()
}

fn model_budget(entries: &[(&str, i64)]) -> BTreeMap<String, JsonData> {
    entries
        .iter()
        .map(|(name, limit)| {
            (
                (*name).to_owned(),
                JsonData::Number(serde_json::Number::from(*limit)),
            )
        })
        .collect()
}

#[rstest]
#[case::no_post_no_common(false, false)]
#[case::no_post_common(false, true)]
#[case::post_no_common(true, false)]
#[case::post_common(true, true)]
#[tokio::test]
async fn post_and_common_flags_four_combinations(
    #[case] post_enabled: bool,
    #[case] run_common_checks: bool,
) {
    let rig = Rig::new();
    let mut data = JsonObject::new();
    let token = principal(r#"{"api_key":"sk-test-key-1234567890","user_id":"u1"}"#);
    let outcome = if post_enabled {
        Box::pin(run_post_custom_checks(
            token,
            &mut data,
            CHAT_ROUTE,
            &checks(run_common_checks),
            &rig.ports(),
        ))
        .await
    } else {
        Ok(token)
    };
    outcome.unwrap();
    let logs = seen(&rig.log);
    let access_called = logs.iter().any(|entry| entry.starts_with("access:"));
    assert_eq!(
        access_called,
        post_enabled && run_common_checks,
        "post={post_enabled} common={run_common_checks} logs={logs:?}"
    );
    let post_called = logs.iter().any(|entry| entry.starts_with("user_budget:"));
    assert_eq!(post_called, post_enabled);
}

#[tokio::test]
async fn end_user_hard_before_expiry_even_zero_cost() {
    let mut rig = Rig::new();
    rig.end_users.row = Some(end_user_row());
    rig.end_user_budget.failure = Some(budget_failure(422));
    rig.zero.zero = true;
    rig.reply(Some("gpt-4"));
    let token = principal(
        r#"{"api_key":"sk-test-key-1234567890","end_user_id":"eu-1","expires":"2020-01-01T00:00:00+00:00"}"#,
    );
    let failure = Box::pin(run_post_custom_checks(
        token,
        &mut JsonObject::new(),
        CHAT_ROUTE,
        &checks(false),
        &rig.ports(),
    ))
    .await
    .unwrap_err();
    let exception = wire(&failure);
    assert_eq!(exception.error_type, "budget_exceeded");
    assert_eq!(exception.code, "422");
    assert_eq!(
        seen(&rig.log),
        vec![
            "end_user:eu-1".to_owned(),
            "end_user_budget:eu-1:/v1/chat/completions".to_owned()
        ]
    );
}

#[tokio::test]
async fn end_user_lookup_faults_map_to_budget_errors() {
    let mut budget_lookup = Rig::new();
    budget_lookup.end_users.fault = Some(LookupFault::Budget);
    let budget_token = principal(r#"{"api_key":"sk-test-key-1234567890","end_user_id":"eu-1"}"#);
    let failure = Box::pin(run_post_custom_checks(
        budget_token,
        &mut JsonObject::new(),
        CHAT_ROUTE,
        &checks(false),
        &budget_lookup.ports(),
    ))
    .await
    .unwrap_err();
    let exception = wire(&failure);
    assert_eq!(exception.error_type, "budget_exceeded");
    assert_eq!(exception.code, "422");

    let mut other_lookup = Rig::new();
    other_lookup.end_users.fault = Some(LookupFault::Other);
    other_lookup.reply(Some("gpt-4"));
    let other_token = principal(r#"{"api_key":"sk-test-key-1234567890","end_user_id":"eu-1"}"#);
    Box::pin(run_post_custom_checks(
        other_token,
        &mut JsonObject::new(),
        CHAT_ROUTE,
        &checks(false),
        &other_lookup.ports(),
    ))
    .await
    .unwrap();
    assert!(
        seen(&other_lookup.log)
            .iter()
            .any(|entry| entry == "user_budget:none")
    );
}

#[tokio::test]
async fn common_flag_controls_access_only() {
    let common = Rig::new();
    let token = principal(r#"{"api_key":"sk-test-key-1234567890","user_id":"u1"}"#);
    Box::pin(run_post_custom_checks(
        token,
        &mut JsonObject::new(),
        CHAT_ROUTE,
        &checks(true),
        &common.ports(),
    ))
    .await
    .unwrap();
    assert!(
        seen(&common.log)
            .iter()
            .any(|entry| entry == "access:/v1/chat/completions")
    );

    let mut without = Rig::new();
    without.access.failure = Some(AuthFailure::Http {
        detail: "model not allowed".to_owned(),
        param: None,
        status_code: 403,
        invalid_virtual_key: false,
    });
    let without_token = principal(r#"{"api_key":"sk-test-key-1234567890","user_id":"u1"}"#);
    Box::pin(run_post_custom_checks(
        without_token,
        &mut JsonObject::new(),
        CHAT_ROUTE,
        &checks(false),
        &without.ports(),
    ))
    .await
    .unwrap();
    assert!(
        !seen(&without.log)
            .iter()
            .any(|entry| entry.starts_with("access:"))
    );
}

#[tokio::test]
async fn access_failure_with_common_checks_is_a_403() {
    let mut failing = Rig::new();
    failing.access.failure = Some(AuthFailure::Http {
        detail: "model not allowed".to_owned(),
        param: None,
        status_code: 403,
        invalid_virtual_key: false,
    });
    let token = principal(r#"{"api_key":"sk-test-key-1234567890","user_id":"u1"}"#);
    let failure = Box::pin(run_post_custom_checks(
        token,
        &mut JsonObject::new(),
        CHAT_ROUTE,
        &checks(true),
        &failing.ports(),
    ))
    .await
    .unwrap_err();
    let exception = wire(&failure);
    assert_eq!(exception.code, "403");
    assert_eq!(exception.message, "model not allowed");
}

#[tokio::test]
async fn key_model_budget_without_database() {
    let rig = Rig::new();
    rig.reply(Some("gpt-4"));
    let token = principal(
        r#"{"api_key":"sk-test-key-1234567890","token":"sk-token-value","model_max_budget":{"gpt-4":5.0}}"#,
    );
    Box::pin(run_post_custom_checks(
        token,
        &mut JsonObject::new(),
        CHAT_ROUTE,
        &checks(false),
        &rig.ports(),
    ))
    .await
    .unwrap();
    let logs = seen(&rig.log);
    assert!(
        logs.iter().any(|entry| entry == "key_budget:gpt-4"),
        "{logs:?}"
    );

    // construct hashes an api_key into the token field, so only a token with neither stays null
    let without_token = Rig::new();
    without_token.reply(Some("gpt-4"));
    let tokenless = principal(r#"{"user_id":"u1","model_max_budget":{"gpt-4":5.0}}"#);
    Box::pin(run_post_custom_checks(
        tokenless,
        &mut JsonObject::new(),
        CHAT_ROUTE,
        &checks(false),
        &without_token.ports(),
    ))
    .await
    .unwrap();
    assert!(
        !seen(&without_token.log)
            .iter()
            .any(|entry| entry.starts_with("key_budget:"))
    );
}

#[tokio::test]
async fn fallback_recomputed_for_later_checks() {
    let mut rig = Rig::new();
    rig.reply(Some("cheap"));
    rig.reply(Some("expensive"));
    rig.user_budget.answer = Some(model_budget(&[("expensive", 3)]));
    let token = principal(
        r#"{"api_key":"sk-test-key-1234567890","user_id":"u1","token":"sk-token-value","model_max_budget":{"cheap":5.0}}"#,
    );
    Box::pin(run_post_custom_checks(
        token,
        &mut JsonObject::new(),
        CHAT_ROUTE,
        &checks(false),
        &rig.ports(),
    ))
    .await
    .unwrap();
    assert_eq!(
        seen(&rig.log),
        vec![
            "model".to_owned(),
            "zero_cost".to_owned(),
            "key_budget:cheap".to_owned(),
            "model".to_owned(),
            "user_budget:u1".to_owned(),
            "user_model:u1:expensive".to_owned(),
        ]
    );
}

#[tokio::test]
async fn free_model_still_attaches_user_budget() {
    let mut rig = Rig::new();
    rig.zero.zero = true;
    rig.reply(Some("free-model"));
    rig.user_budget.answer = Some(model_budget(&[("free-model", 2)]));
    let token = principal(
        r#"{"api_key":"sk-test-key-1234567890","user_id":"u1","token":"sk-token-value","user_model_max_budget":{"free-model":1}}"#,
    );
    let checked = Box::pin(run_post_custom_checks(
        token,
        &mut JsonObject::new(),
        CHAT_ROUTE,
        &checks(false),
        &rig.ports(),
    ))
    .await
    .unwrap();
    let logs = seen(&rig.log);
    assert!(
        logs.iter().any(|entry| entry == "user_budget:u1"),
        "{logs:?}"
    );
    assert!(!logs.iter().any(|entry| entry.starts_with("user_model:")));
    assert!(logs.iter().any(|entry| entry == "zero_cost"), "{logs:?}");
    let attached = token_field(&checked, "user_model_max_budget");
    let JsonData::Object(budget) = attached else {
        panic!("the looked-up user budget is attached");
    };
    assert_eq!(budget.len(), 1);
    assert_eq!(
        budget.get("free-model"),
        Some(&JsonData::Number(serde_json::Number::from(2_i64)))
    );
}

#[tokio::test]
async fn failed_user_lookup_overwrites_custom_budget_null() {
    let rig = Rig::new();
    rig.reply(Some("gpt-4"));
    let token = principal(
        r#"{"api_key":"sk-test-key-1234567890","user_id":"u1","token":"sk-token-value","user_model_max_budget":{"gpt-4":5}}"#,
    );
    let checked = Box::pin(run_post_custom_checks(
        token,
        &mut JsonObject::new(),
        CHAT_ROUTE,
        &checks(false),
        &rig.ports(),
    ))
    .await
    .unwrap();
    assert!(seen(&rig.log).iter().any(|entry| entry == "user_budget:u1"));
    assert_eq!(
        token_field(&checked, "user_model_max_budget"),
        JsonData::Null
    );
}

#[tokio::test]
async fn user_then_end_user_model_checks() {
    let mut rig = Rig::new();
    rig.reply(Some("gpt-4"));
    rig.user_budget.answer = Some(model_budget(&[("gpt-4", 2)]));
    let token = principal(
        r#"{"api_key":"sk-test-key-1234567890","user_id":"u1","end_user_id":"eu-1","token":"sk-token-value","end_user_model_max_budget":{"gpt-4":3}}"#,
    );
    Box::pin(run_post_custom_checks(
        token,
        &mut JsonObject::new(),
        CHAT_ROUTE,
        &checks(false),
        &rig.ports(),
    ))
    .await
    .unwrap();
    assert_eq!(
        seen(&rig.log),
        vec![
            "end_user:eu-1".to_owned(),
            "model".to_owned(),
            "zero_cost".to_owned(),
            "user_budget:u1".to_owned(),
            "user_model:u1:gpt-4".to_owned(),
            "end_user_model:eu-1:gpt-4".to_owned(),
        ]
    );
}

#[tokio::test]
async fn budget_limiter_failure_keeps_its_type() {
    let mut failing = Rig::new();
    failing.reply(Some("gpt-4"));
    failing.end_user_model.failure =
        Some(ErrorClass::BudgetExceeded(Box::new(exceeded_details(422))));
    let token = principal(
        r#"{"api_key":"sk-test-key-1234567890","user_id":"u1","end_user_id":"eu-1","token":"sk-token-value","end_user_model_max_budget":{"gpt-4":3}}"#,
    );
    let failure = Box::pin(run_post_custom_checks(
        token,
        &mut JsonObject::new(),
        CHAT_ROUTE,
        &checks(false),
        &failing.ports(),
    ))
    .await
    .unwrap_err();
    let exception = wire(&failure);
    assert_eq!(exception.error_type, "budget_exceeded");
    assert_eq!(exception.code, "422");
}

#[tokio::test]
async fn other_limiter_failure_is_a_401() {
    let mut failing = Rig::new();
    failing.reply(Some("gpt-4"));
    failing.end_user_model.failure = Some(ErrorClass::Unclassified(Box::new(ErrorContext {
        message: "limiter failed".to_owned(),
        model: None,
        provider: None,
        max_retries: None,
        num_retries: None,
        body_type: None,
        body_param: None,
        body_code: None,
    })));
    let token = principal(
        r#"{"api_key":"sk-test-key-1234567890","user_id":"u1","end_user_id":"eu-1","token":"sk-token-value","end_user_model_max_budget":{"gpt-4":3}}"#,
    );
    let failure = Box::pin(run_post_custom_checks(
        token,
        &mut JsonObject::new(),
        CHAT_ROUTE,
        &checks(false),
        &failing.ports(),
    ))
    .await
    .unwrap_err();
    let exception = wire(&failure);
    assert_eq!(exception.error_type, "auth_error");
    assert_eq!(exception.code, "401");
    assert_eq!(exception.message, "Authentication Error, limiter failed");
}

#[tokio::test]
async fn project_metadata_refresh_missing_row_unchanged() {
    let rig = Rig::new();
    let token = principal(
        r#"{"api_key":"sk-test-key-1234567890","user_id":"u1","project_id":"p1","project_metadata":{"who":"keep"},"project_alias":"old"}"#,
    );
    let checked = Box::pin(run_post_custom_checks(
        token,
        &mut JsonObject::new(),
        CHAT_ROUTE,
        &checks(false),
        &rig.ports(),
    ))
    .await
    .unwrap();
    assert!(seen(&rig.log).iter().any(|entry| entry == "project:p1"));
    let rebuilt = PostToken::new(&checked).unwrap();
    let kept = rebuilt.view.project_metadata.as_ref().unwrap();
    assert_eq!(
        kept.0.get("who"),
        Some(&JsonData::String("keep".to_owned()))
    );
    assert_eq!(rebuilt.view.project_alias.as_deref(), Some("old"));
}

#[tokio::test]
async fn project_metadata_found_row_replaces_token() {
    let mut found = Rig::new();
    found.projects.row = Some((
        Some(Payload(BTreeMap::from([(
            "team".to_owned(),
            JsonData::String("t1".to_owned()),
        )]))),
        Some("new".to_owned()),
    ));
    let token = principal(
        r#"{"api_key":"sk-test-key-1234567890","user_id":"u1","project_id":"p1","project_metadata":{"who":"keep"},"project_alias":"old"}"#,
    );
    let checked = Box::pin(run_post_custom_checks(
        token,
        &mut JsonObject::new(),
        CHAT_ROUTE,
        &checks(false),
        &found.ports(),
    ))
    .await
    .unwrap();
    let rebuilt = PostToken::new(&checked).unwrap();
    let replaced = rebuilt.view.project_metadata.as_ref().unwrap();
    assert_eq!(
        replaced.0.get("team"),
        Some(&JsonData::String("t1".to_owned()))
    );
    assert_eq!(rebuilt.view.project_alias.as_deref(), Some("new"));
}

#[tokio::test]
async fn no_common_gate_or_reservation_here() {
    let rig = Rig::new();
    rig.reply(Some("gpt-4"));
    let token = principal(
        r#"{"api_key":"sk-test-key-1234567890","user_id":"u1","token":"sk-token-value","model_max_budget":{"gpt-4":5.0}}"#,
    );
    Box::pin(run_post_custom_checks(
        token,
        &mut JsonObject::new(),
        CHAT_ROUTE,
        &checks(false),
        &rig.ports(),
    ))
    .await
    .unwrap();
    assert_eq!(
        seen(&rig.log),
        vec![
            "model".to_owned(),
            "zero_cost".to_owned(),
            "key_budget:gpt-4".to_owned(),
            "model".to_owned(),
            "user_budget:u1".to_owned(),
        ]
    );
}

#[tokio::test]
async fn expired_token_rejected_with_hashed_key_param() {
    let rig = Rig::new();
    // construct replaces the token field with the api_key hash, so the abbreviation is the hash's tail
    let token = principal(
        r#"{"api_key":"sk-test-key-1234567890","user_id":"u1","expires":"2020-01-01T00:00:00+00:00"}"#,
    );
    let failure = Box::pin(run_post_custom_checks(
        token,
        &mut JsonObject::new(),
        CHAT_ROUTE,
        &checks(false),
        &rig.ports(),
    ))
    .await
    .unwrap_err();
    let exception = wire(&failure);
    assert_eq!(exception.error_type, "expired_key");
    assert_eq!(exception.code, "401");
    assert_eq!(exception.param.as_deref(), Some("sk-...7bc1"));
}

#[tokio::test]
async fn zero_cost_skips_both_model_budgets() {
    let mut rig = Rig::new();
    rig.zero.zero = true;
    rig.reply(Some("free-model"));
    let token = principal(
        r#"{"api_key":"sk-test-key-1234567890","end_user_id":"eu-1","token":"sk-token-value","model_max_budget":{"gpt-4":5.0},"end_user_model_max_budget":{"gpt-4":3}}"#,
    );
    Box::pin(run_post_custom_checks(
        token,
        &mut JsonObject::new(),
        CHAT_ROUTE,
        &checks(false),
        &rig.ports(),
    ))
    .await
    .unwrap();
    let logs = seen(&rig.log);
    assert!(logs.iter().any(|entry| entry == "zero_cost"), "{logs:?}");
    assert!(
        !logs.iter().any(|entry| entry.starts_with("key_budget:")),
        "{logs:?}"
    );
    assert!(
        !logs
            .iter()
            .any(|entry| entry.starts_with("end_user_model:")),
        "{logs:?}"
    );
}

#[tokio::test]
async fn empty_end_user_budget_map_skips_end_user_model_check() {
    let rig = Rig::new();
    rig.reply(Some("gpt-4"));
    let token = principal(
        r#"{"api_key":"sk-test-key-1234567890","end_user_id":"eu-1","end_user_model_max_budget":{}}"#,
    );
    Box::pin(run_post_custom_checks(
        token,
        &mut JsonObject::new(),
        CHAT_ROUTE,
        &checks(false),
        &rig.ports(),
    ))
    .await
    .unwrap();
    let logs = seen(&rig.log);
    assert!(
        logs.iter().any(|entry| entry == "end_user:eu-1"),
        "{logs:?}"
    );
    assert!(
        !logs
            .iter()
            .any(|entry| entry.starts_with("end_user_model:")),
        "{logs:?}"
    );
}

#[tokio::test]
async fn empty_models_skip_key_budget() {
    let rig = Rig::new();
    let token = principal(
        r#"{"api_key":"sk-test-key-1234567890","token":"sk-token-value","model_max_budget":{"gpt-4":5.0}}"#,
    );
    Box::pin(run_post_custom_checks(
        token,
        &mut JsonObject::new(),
        CHAT_ROUTE,
        &checks(false),
        &rig.ports(),
    ))
    .await
    .unwrap();
    // an empty model list must not enforce, and its recompute must not ask for the model again
    assert_eq!(
        seen(&rig.log),
        vec!["model".to_owned(), "user_budget:none".to_owned()]
    );
}

#[tokio::test]
async fn no_router_never_probes_zero_cost() {
    let mut rig = Rig::new();
    rig.zero.zero = true;
    rig.reply(Some("gpt-4"));
    let token = principal(
        r#"{"api_key":"sk-test-key-1234567890","token":"sk-token-value","model_max_budget":{"gpt-4":5.0}}"#,
    );
    let mut settings = checks(false);
    settings.has_router = false;
    Box::pin(run_post_custom_checks(
        token,
        &mut JsonObject::new(),
        CHAT_ROUTE,
        &settings,
        &rig.ports(),
    ))
    .await
    .unwrap();
    assert_eq!(
        seen(&rig.log),
        vec![
            "model".to_owned(),
            "key_budget:gpt-4".to_owned(),
            "model".to_owned(),
            "user_budget:none".to_owned(),
        ]
    );
}

#[tokio::test]
async fn common_checks_skip_immediate_end_user_budget() {
    let mut rig = Rig::new();
    rig.end_users.row = Some(end_user_row());
    rig.end_user_budget.failure = Some(budget_failure(422));
    let token =
        principal(r#"{"api_key":"sk-test-key-1234567890","end_user_id":"eu-1","user_id":"u1"}"#);
    Box::pin(run_post_custom_checks(
        token,
        &mut JsonObject::new(),
        CHAT_ROUTE,
        &checks(true),
        &rig.ports(),
    ))
    .await
    .unwrap();
    let logs = seen(&rig.log);
    assert!(
        logs.iter().any(|entry| entry == "end_user:eu-1"),
        "{logs:?}"
    );
    assert!(
        !logs
            .iter()
            .any(|entry| entry.starts_with("end_user_budget:")),
        "{logs:?}"
    );
}
