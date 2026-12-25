#![cfg(test)]

use axum::http::StatusCode;
use betterlite_server_base::caller_identity::PROXY_ADMIN_ROLE;
use betterlite_server_base::management_guards::amounts::Amount as LimitAmount;
use rstest::rstest;
use rust_decimal::Decimal;

use crate::budget_api::caller::Caller;
use crate::budget_api::input::validate_amounts;
use crate::budget_api::service::BudgetContext;
use crate::budget_api::store::{BudgetStore as _, BudgetStoreError};
use crate::budget_api::values::ValuesMode;

mod behaviors;
mod roles;
mod support;

use self::support::{
    PostgresCase, create_budget, delete_request, failure, json, rejection_text, request, values,
};

#[rstest]
#[case::nan(LimitAmount::Nan, "nan")]
#[case::positive_infinity(LimitAmount::PositiveInfinity, "inf")]
#[case::negative_infinity(LimitAmount::NegativeInfinity, "-inf")]
#[case::negative_five(LimitAmount::Finite(Decimal::new(-5, 0)), "-5")]
#[tokio::test]
async fn reject_nonfinite_max(#[case] amount: LimitAmount, #[case] received: &str) {
    let (status, body) = failure(validate_amounts(Some(amount), None).unwrap_err()).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        rejection_text(&body),
        format!("max_budget must be a non-negative finite number. Received: {received}")
    );
}

#[rstest]
#[case::nan(LimitAmount::Nan, "nan")]
#[case::positive_infinity(LimitAmount::PositiveInfinity, "inf")]
#[case::negative_two_and_a_half(LimitAmount::Finite(Decimal::new(-25, 1)), "-2.5")]
#[tokio::test]
async fn reject_nonfinite_soft(#[case] amount: LimitAmount, #[case] received: &str) {
    let (status, body) = failure(validate_amounts(None, Some(amount)).unwrap_err()).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        rejection_text(&body),
        format!("soft_budget must be a non-negative finite number. Received: {received}")
    );
}

// The persisted create defaults, Decimal fields, update presence rules and read/delete results.
#[tokio::test]
async fn postgres_budget_rows() {
    let case = PostgresCase::provision().await;
    let generated = created_defaults(&case).await;
    created_fields(&case).await;
    updated_keeps_the_unsupplied_fields(&case).await;
    updated_keeps_the_reset_when_duration_is_omitted(&case).await;
    updated_keeps_an_explicit_reset(
        &case,
        r#"{"budget_id":"budget-rows","budget_duration":"1h","budget_reset_at":null}"#,
        None,
        "1h",
    )
    .await;
    updated_keeps_an_explicit_reset(
        &case,
        r#"{"budget_id":"budget-rows","budget_duration":"1d","budget_reset_at":"2031-05-06T07:08:09Z"}"#,
        Some("2031-05-06T07:08:09Z"),
        "1d",
    )
    .await;
    updated_clears_the_reset_with_the_duration(&case).await;
    inspected_rows(&case, &generated).await;
    case.close().await;
}

// Rejected writes leave no row, and the database's own constraint and decode failures surface.
#[tokio::test]
async fn postgres_budget_failures() {
    let case = PostgresCase::provision().await;
    let rejected = refused_create(&case, r#"{"budget_id":"rejected","max_budget":-1}"#).await;
    assert_eq!(
        rejected,
        "max_budget must be a non-negative finite number. Received: -1"
    );
    assert!(case.store.find_one("rejected").await.unwrap().is_none());
    create_budget(&case, r#"{"budget_id":"kept","max_budget":1}"#).await;
    let duplicate = refused_create(&case, r#"{"budget_id":"kept","max_budget":9}"#).await;
    assert_eq!(duplicate, "Budget with id 'kept' already exists.");
    assert_eq!(
        case.store
            .find_one("kept")
            .await
            .unwrap()
            .unwrap()
            .max_budget,
        Some(Decimal::new(1, 0))
    );
    absent_rows(&case).await;
    linked_delete(&case).await;
    broken_schema(&case).await;
    case.close().await;
}

// Create with an empty body takes the database UUID and the actor fallback, and keeps every default null.
async fn created_defaults(case: &PostgresCase) -> String {
    let anonymous = Caller {
        user_id: None,
        user_role: Some(String::from(PROXY_ADMIN_ROLE)),
        admin_view: true,
    };
    let context = BudgetContext {
        store: Some(&case.store),
        caller: &anonymous,
    };
    let minimal = context
        .write(ValuesMode::Create, request("{}"), &case.clock.clock())
        .await
        .unwrap();
    let generated = minimal.budget_id.clone().unwrap();
    assert_eq!(generated.len(), 36);
    assert_eq!(generated.matches('-').count(), 4);
    assert!(minimal.max_budget.is_none());
    assert!(minimal.soft_budget.is_none());
    assert!(minimal.budget_duration.is_none());
    assert!(minimal.model_max_budget.is_none());
    assert!(minimal.budget_reset_at.is_none());
    assert_eq!(minimal.allowed_models, Some(Vec::new()));
    assert_eq!(minimal.created_by, "default_user_id");
    assert_eq!(minimal.updated_by, "default_user_id");
    assert!(minimal.created_at.ends_with('Z'));
    generated
}

// Create writes every field, the Decimal amounts exactly and model_max_budget as a jsonb object.
async fn created_fields(case: &PostgresCase) {
    let created = case
        .context()
        .write(
            ValuesMode::Create,
            request(
                r#"{"budget_id":"budget-rows","max_budget":12.5,"soft_budget":0,"max_parallel_requests":4,"tpm_limit":100,"rpm_limit":60,"tpd_limit":1000,"model_max_budget":{"gpt-4o":{"max_budget":5,"budget_duration":"1d"}},"budget_duration":"1d"}"#,
            ),
            &case.clock.clock(),
        )
        .await
        .unwrap();
    assert_eq!(created.budget_id.as_deref(), Some("budget-rows"));
    assert_eq!(created.max_budget, Some(Decimal::new(125, 1)));
    assert_eq!(created.soft_budget, Some(Decimal::new(0, 0)));
    assert_eq!(created.max_parallel_requests, Some(4));
    assert_eq!(created.tpm_limit, Some(100));
    assert_eq!(created.rpm_limit, Some(60));
    assert_eq!(created.tpd_limit, Some(1000));
    assert_eq!(
        created.model_max_budget,
        Some(json(
            r#"{"gpt-4o":{"budget_duration":"1d","max_budget":5}}"#
        ))
    );
    assert_eq!(
        created.budget_reset_at.as_deref(),
        Some("2030-01-02T00:00:00Z")
    );
    assert_eq!(created.created_by, "admin-user");
    assert_eq!(created.updated_by, "admin-user");
    assert_eq!(
        case.database.model_max_budget_type("budget-rows").await,
        "object"
    );
}

// A patch of one cleared field and a new duration leaves the other columns and the model budget alone.
async fn updated_keeps_the_unsupplied_fields(case: &PostgresCase) {
    let updated = case
        .context()
        .write(
            ValuesMode::Update,
            request(r#"{"budget_id":"budget-rows","soft_budget":null,"budget_duration":"1h"}"#),
            &case.clock.clock(),
        )
        .await
        .unwrap();
    assert_eq!(updated.soft_budget, None);
    assert_eq!(updated.max_budget, Some(Decimal::new(125, 1)));
    assert_eq!(
        updated.budget_reset_at.as_deref(),
        Some("2030-01-01T01:00:00Z")
    );
    assert_eq!(
        updated.model_max_budget,
        Some(json(
            r#"{"gpt-4o":{"budget_duration":"1d","max_budget":5}}"#
        ))
    );
    assert_eq!(updated.updated_by, "admin-user");
    assert_eq!(
        case.store.find_one("budget-rows").await.unwrap(),
        Some(updated.clone())
    );
}

// An omitted duration and reset leave the stored reset time untouched.
async fn updated_keeps_the_reset_when_duration_is_omitted(case: &PostgresCase) {
    let updated = case
        .context()
        .write(
            ValuesMode::Update,
            request(r#"{"budget_id":"budget-rows","max_parallel_requests":null}"#),
            &case.clock.clock(),
        )
        .await
        .unwrap();
    assert_eq!(
        updated.budget_reset_at.as_deref(),
        Some("2030-01-01T01:00:00Z")
    );
    assert_eq!(updated.budget_duration.as_deref(), Some("1h"));
    assert_eq!(updated.max_parallel_requests, None);
    assert_eq!(updated.tpm_limit, Some(100));
}

// An explicit reset, a time or a null, wins over the duration, and the new duration is stored beside it.
async fn updated_keeps_an_explicit_reset(
    case: &PostgresCase,
    patch: &str,
    reset: Option<&str>,
    duration: &str,
) {
    let updated = case
        .context()
        .write(ValuesMode::Update, request(patch), &case.clock.clock())
        .await
        .unwrap();
    assert_eq!(updated.budget_reset_at.as_deref(), reset);
    assert_eq!(updated.budget_duration.as_deref(), Some(duration));
}

// Clearing the duration with an explicit null clears the reset time too.
async fn updated_clears_the_reset_with_the_duration(case: &PostgresCase) {
    let updated = case
        .context()
        .write(
            ValuesMode::Update,
            request(r#"{"budget_id":"budget-rows","budget_duration":null}"#),
            &case.clock.clock(),
        )
        .await
        .unwrap();
    assert_eq!(updated.budget_duration, None);
    assert_eq!(updated.budget_reset_at, None);
}

// find_many drops duplicates and unknown ids, list returns every row, and delete returns the removed row.
async fn inspected_rows(case: &PostgresCase, generated: &str) {
    create_budget(case, r#"{"budget_id":"budget-other","max_budget":0.5}"#).await;
    let found = case
        .store
        .find_many(&[
            String::from("budget-rows"),
            String::from("budget-other"),
            String::from("budget-rows"),
            String::from("absent"),
        ])
        .await
        .unwrap();
    let mut found_ids: Vec<&str> = found
        .iter()
        .filter_map(|budget| budget.budget_id.as_deref())
        .collect();
    found_ids.sort_unstable();
    assert_eq!(found_ids, vec!["budget-other", "budget-rows"]);
    let listed = case.store.list().await.unwrap();
    let mut listed_ids: Vec<&str> = listed
        .iter()
        .filter_map(|budget| budget.budget_id.as_deref())
        .collect();
    listed_ids.sort_unstable();
    let mut expected_ids = vec!["budget-other", "budget-rows", generated];
    expected_ids.sort_unstable();
    assert_eq!(listed_ids, expected_ids);
    let deleted = case
        .context()
        .delete(delete_request(r#"{"id":"budget-other"}"#))
        .await
        .unwrap();
    assert_eq!(deleted.budget_id.as_deref(), Some("budget-other"));
    assert!(case.store.find_one("budget-other").await.unwrap().is_none());
}

// A refused create answers 400 with the named detail text, before the store is touched.
async fn refused_create(case: &PostgresCase, body: &str) -> String {
    let (status, response) = failure(
        case.context()
            .write(ValuesMode::Create, request(body), &case.clock.clock())
            .await
            .unwrap_err(),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    rejection_text(&response)
}

// Unknown ids answer None from both writes.
async fn absent_rows(case: &PostgresCase) {
    assert!(case.store.delete("absent").await.unwrap().is_none());
    assert!(
        case.store
            .update("absent", values(r#"{"updated_by":"seed"}"#))
            .await
            .unwrap()
            .is_none()
    );
}

// A row still referenced by an organization keeps the database's foreign-key failure.
async fn linked_delete(case: &PostgresCase) {
    create_budget(case, r#"{"budget_id":"linked","max_budget":2}"#).await;
    case.database
        .execute(
            r#"INSERT INTO "LiteLLM_OrganizationTable" ("organization_id","organization_alias","budget_id","created_by","updated_by") VALUES ('org-linked','linked','linked','seed','seed')"#,
        )
        .await;
    let reference_error = case.store.delete("linked").await.unwrap_err();
    assert!(matches!(reference_error, BudgetStoreError::Database(_)));
    assert!(case.store.find_one("linked").await.unwrap().is_some());
}

// A column the row model needs and a missing table both surface as typed store errors.
async fn broken_schema(case: &PostgresCase) {
    case.database
        .execute(r#"ALTER TABLE "LiteLLM_BudgetTable" DROP COLUMN "created_by" CASCADE"#)
        .await;
    let decode_error = case.store.find_one("kept").await.unwrap_err();
    assert!(matches!(decode_error, BudgetStoreError::Decode(_)));
    case.database
        .execute(r#"DROP TABLE "LiteLLM_BudgetTable" CASCADE"#)
        .await;
    let list_error = case.store.list().await.unwrap_err();
    assert!(matches!(list_error, BudgetStoreError::Query(_)));
}
