use std::collections::BTreeMap;

use axum::http::StatusCode;
use betterlite_config::sections::budget_reset::BudgetResetSettings;
use betterlite_config::sections::user_update::Settings as Defaults;
use betterlite_core::budget_reset::{ResetClocks, budget_duration_error};
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_server_base::management_guards::error::ManagementGuardError;
use jiff::tz::TimeZoneDatabase;
use serde_json::Number;

use crate::key_patch_fields::Row;
use crate::user_update::error::{UpdateDetail, UserUpdateError};
use crate::user_update::params::{check_finite_spend, request_projection, sent_field};
use crate::user_update::tests::fixtures::Scripted;

use super::support::{admin, now, parse, run, run_with};

fn values_of(effects: &Scripted) -> Row {
    effects.values().expect("the write carries a payload")
}

fn number(value: i64) -> JsonData {
    JsonData::Number(Number::from(value))
}

fn float_number(value: f64) -> JsonData {
    JsonData::Number(Number::from_f64(value).expect("a finite JSON float"))
}

fn text(value: &str) -> JsonData {
    JsonData::String(value.to_owned())
}

fn reset_text(values: &Row) -> &str {
    match values.get("budget_reset_at") {
        Some(JsonData::String(text)) => text,
        other => panic!("expected a reset instant, found {other:?}"),
    }
}

#[tokio::test]
async fn patch_omitted_null_empty() {
    let effects = Scripted::connected();
    run(
        r#"{"user_id":"u-1","user_alias":null,"models":[],"metadata":{}}"#,
        &admin(),
        &effects,
    )
    .await
    .expect("the update succeeds");

    let values = values_of(&effects);
    assert_eq!(values.len(), 1);
    assert_eq!(values.get("user_id"), Some(&text("u-1")));
}

#[tokio::test]
async fn patch_false_zero_empty_string() {
    let effects = Scripted::connected();
    run(
        r#"{"user_id":"u-1","blocked":false,"max_parallel_requests":0,"tpm_limit":0,"user_alias":""}"#,
        &admin(),
        &effects,
    )
    .await
    .expect("the update succeeds");

    let values = values_of(&effects);
    assert_eq!(values.get("blocked"), Some(&JsonData::Bool(false)));
    assert_eq!(values.get("max_parallel_requests"), Some(&number(0)));
    assert_eq!(values.get("tpm_limit"), Some(&number(0)));
    assert_eq!(values.get("user_alias"), Some(&text("")));
}

#[tokio::test]
async fn model_budget_null_clear() {
    let effects = Scripted::connected();
    run(
        r#"{"user_id":"u-1","model_max_budget":null}"#,
        &admin(),
        &effects,
    )
    .await
    .expect("the update succeeds");

    let values = values_of(&effects);
    assert_eq!(
        values.get("model_max_budget"),
        Some(&JsonData::Object(BTreeMap::new()))
    );
}

#[tokio::test]
async fn model_budget_invalid_400() {
    let effects = Scripted::connected();
    let failure = run(
        r#"{"user_id":"u-1","model_max_budget":{"gpt-4":"abc"}}"#,
        &admin(),
        &effects,
    )
    .await
    .expect_err("the adapter rejects the entry");

    let UserUpdateError::Http { status, detail } = failure else {
        panic!("expected an HTTPException");
    };
    assert_eq!(status, 400);
    assert_eq!(
        detail,
        UpdateDetail::Text(String::from(
            "1 validation error for dict[str,float|BudgetConfig]\n  gpt-4\n    Input should be a valid number or BudgetConfig"
        ))
    );
    assert!(effects.order().is_empty());
}

#[tokio::test]
async fn model_budget_validation_not_coercion() {
    let effects = Scripted::connected();
    run(
        r#"{"user_id":"u-1","model_max_budget":{"gpt-4":"1.5"}}"#,
        &admin(),
        &effects,
    )
    .await
    .expect("the numeric string validates");

    let values = values_of(&effects);
    let Some(JsonData::Object(budgets)) = values.get("model_max_budget") else {
        panic!("expected the budget map");
    };
    assert_eq!(budgets.get("gpt-4"), Some(&text("1.5")));
}

#[tokio::test]
async fn duration_clear_and_reset() {
    duration_sets_reset().await;
    duration_null_clears().await;
    duration_rejects_invalid().await;
}

async fn duration_sets_reset() {
    let effects = Scripted::connected();
    run(
        r#"{"user_id":"u-1","budget_duration":"30d"}"#,
        &admin(),
        &effects,
    )
    .await
    .expect("the update succeeds");
    let values = values_of(&effects);
    assert_eq!(values.get("budget_duration"), Some(&text("30d")));
    assert_eq!(reset_text(&values), "2026-02-01T00:00:00Z");
}

async fn duration_null_clears() {
    let cleared = Scripted::connected();
    run(
        r#"{"user_id":"u-1","budget_duration":null}"#,
        &admin(),
        &cleared,
    )
    .await
    .expect("the update succeeds");
    let values = values_of(&cleared);
    assert_eq!(values.get("budget_duration"), Some(&JsonData::Null));
    assert_eq!(values.get("budget_reset_at"), Some(&JsonData::Null));
}

async fn duration_rejects_invalid() {
    let rejected = Scripted::connected();
    let failure = run(
        r#"{"user_id":"u-1","budget_duration":"not-a-duration"}"#,
        &admin(),
        &rejected,
    )
    .await
    .expect_err("the duration validator rejects the value");
    let UserUpdateError::Guard(error) = failure else {
        panic!("expected a guard failure");
    };
    let expected = budget_duration_error(
        Some("not-a-duration"),
        &BudgetResetSettings::default(),
        ResetClocks {
            reset_now: now(),
            calendar_now: now(),
            calendar_timezone: None,
        },
        &TimeZoneDatabase::from_env(),
    )
    .expect("the validator names its failure");
    assert_eq!(
        error.as_ref(),
        &ManagementGuardError::BudgetDuration {
            message: expected,
            status: StatusCode::BAD_REQUEST,
        }
    );
    assert!(!rejected.executed("update"));
}

#[tokio::test]
async fn internal_role_defaults() {
    let config = Defaults {
        max_internal_user_budget: Some(Number::from(100_i32)),
        internal_user_budget_duration: Some(String::from("30d")),
    };
    let effects = Scripted::connected();
    run_with(
        &parse(r#"{"user_id":"u-1","user_role":"internal_user"}"#),
        &admin(),
        &config,
        &effects,
    )
    .await
    .expect("the update succeeds");
    let values = values_of(&effects);
    assert_eq!(values.get("max_budget"), Some(&number(100)));
    assert_eq!(values.get("budget_duration"), Some(&text("30d")));
    assert_eq!(reset_text(&values), "2026-02-01T00:00:00Z");

    let explicit = Scripted::connected();
    run_with(
        &parse(r#"{"user_id":"u-1","user_role":"internal_user","max_budget":9}"#),
        &admin(),
        &config,
        &explicit,
    )
    .await
    .expect("the update succeeds");
    let explicit_values = values_of(&explicit);
    // UpdateUserRequest.max_budget is a float, so pydantic's dump carries the sent integer as 9.0.
    assert_eq!(explicit_values.get("max_budget"), Some(&float_number(9.0)));
    assert_eq!(explicit_values.get("budget_duration"), Some(&text("30d")));
}

#[tokio::test]
async fn explicit_null_suppresses_defaults() {
    let config = Defaults {
        max_internal_user_budget: Some(Number::from(100_i32)),
        internal_user_budget_duration: Some(String::from("30d")),
    };
    let effects = Scripted::connected();
    run_with(
        &parse(
            r#"{"user_id":"u-1","user_role":"internal_user","max_budget":null,"budget_duration":null}"#,
        ),
        &admin(),
        &config,
        &effects,
    )
    .await
    .expect("the update succeeds");

    let values = values_of(&effects);
    assert_eq!(values.get("max_budget"), Some(&JsonData::Null));
    assert_eq!(values.get("budget_duration"), Some(&JsonData::Null));
    assert_eq!(values.get("budget_reset_at"), Some(&JsonData::Null));
}

#[tokio::test]
async fn spend_nonfinite_before_write() {
    let value: JsonData = serde_json::from_str("1e400").expect("an overflowing JSON number");
    let mut values = Row::new();
    values.insert("spend".to_owned(), value.clone());
    let failure = check_finite_spend(&values).expect_err("the guard rejects the overflowing spend");
    // serde_json keeps the arbitrary-precision literal and writes the exponent with its sign
    assert!(
        matches!(&failure, UserUpdateError::SpendRange { received } if received == "1e+400"),
        "the overflowing spend keeps its literal in a range failure"
    );
    let exception = failure.route_exception();
    assert_eq!(exception.error_type, "auth_error");
    assert_eq!(exception.code, "400");
    assert_eq!(
        exception.message,
        "{'error': 'spend is outside the range betterlite can represent. Received: 1e+400'}"
    );

    let mut effects = Scripted::connected();
    effects.extra_values.insert("spend".to_owned(), value);
    let write_failure = run(r#"{"user_id":"u-1"}"#, &admin(), &effects)
        .await
        .expect_err("the guard runs before any write");
    let UserUpdateError::SpendRange { received } = write_failure else {
        panic!("expected a spend range failure");
    };
    assert_eq!(received, "1e+400");
    assert!(!effects.executed("upsert_permission"));
    assert!(!effects.executed("update"));
}

#[test]
fn request_projection_drops_null_fields() {
    let request = parse(r#"{"user_id":"u-1","user_alias":"Kept","metadata":null}"#);
    let projection = request_projection(&request).expect("the projected request");

    assert_eq!(projection.get("user_id"), Some(&text("u-1")));
    assert_eq!(projection.get("user_alias"), Some(&text("Kept")));
    assert!(
        !projection.contains_key("metadata"),
        "an explicit null is not part of the projection"
    );
}

#[test]
fn sent_field_reads_explicit_nulls() {
    let sent = parse(r#"{"user_id":"u-1","model_max_budget":null}"#);
    assert!(
        sent_field(&sent, "model_max_budget"),
        "an explicit null still counts as sent"
    );

    let omitted = parse(r#"{"user_id":"u-1"}"#);
    assert!(
        !sent_field(&omitted, "model_max_budget"),
        "an omitted field is not sent"
    );
}

#[tokio::test]
async fn model_budget_config_limits() {
    let valid = Scripted::connected();
    run(
        r#"{"user_id":"u-1","model_max_budget":{"gpt-4":{"max_budget":5,"tpm_limit":3.0,"rpm_limit":2,"budget_duration":"30d"}}}"#,
        &admin(),
        &valid,
    )
    .await
    .expect("whole-number limits and a duration form a BudgetConfig");

    let rejected = Scripted::connected();
    let failure = run(
        r#"{"user_id":"u-1","model_max_budget":{"gpt-4":{"tpm_limit":1.5}}}"#,
        &admin(),
        &rejected,
    )
    .await
    .expect_err("a fractional tpm_limit is not an integer");

    let UserUpdateError::Http { status, detail } = failure else {
        panic!("expected an HTTPException");
    };
    assert_eq!(status, 400);
    assert_eq!(
        detail,
        UpdateDetail::Text(String::from(
            "1 validation error for dict[str,float|BudgetConfig]\n  gpt-4\n    Input should be a valid number or BudgetConfig"
        ))
    );
    assert!(rejected.order().is_empty());
}

#[tokio::test]
async fn missing_response_400() {
    let mut effects = Scripted::connected();
    effects.update_response = None;
    let failure = run(r#"{"user_id":"u-1"}"#, &admin(), &effects)
        .await
        .expect_err("no response is the documented failure");

    let UserUpdateError::Http { status, detail } = failure else {
        panic!("expected an HTTPException");
    };
    assert_eq!(status, 400);
    assert_eq!(
        detail,
        UpdateDetail::Error(String::from("Failed to update user"))
    );
    assert!(effects.executed("update"));
    assert!(!effects.executed("reread"));
}
