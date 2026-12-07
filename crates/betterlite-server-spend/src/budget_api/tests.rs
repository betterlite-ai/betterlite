#![cfg(test)]

use std::sync::Arc;

use axum::http::StatusCode;
use betterlite_server_base::management_guards::amounts::Amount as LimitAmount;
use rstest::rstest;
use rust_decimal::Decimal;

use crate::budget_api::caller::{Caller, PROXY_ADMIN_ROLE};
use crate::budget_api::input::validate_amounts;
use crate::budget_api::postgres::PostgresBudgetStore;
use crate::budget_api::service::BudgetContext;
use crate::budget_api::store::{BudgetStore as _, BudgetStoreError};
use crate::budget_api::values::ValuesMode;

mod behaviors;
mod support;

use self::support::{
    Database, TestClock, caller, delete_request, failure, json, rejection_text, request, values,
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

#[tokio::test]
async fn postgres_budget_rows() {
    let database = Database::provision().await;
    let store = PostgresBudgetStore::new(Arc::clone(&database.store));
    let admin = caller(PROXY_ADMIN_ROLE);
    let anonymous = Caller {
        user_id: None,
        user_role: Some(String::from(PROXY_ADMIN_ROLE)),
        admin_view: true,
    };
    let anonymous_context = BudgetContext {
        store: Some(&store),
        caller: &anonymous,
    };
    let admin_context = BudgetContext {
        store: Some(&store),
        caller: &admin,
    };
    let clock = TestClock::new();

    let minimal = anonymous_context
        .write(ValuesMode::Create, request("{}"), &clock.clock())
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

    let created = admin_context
        .write(ValuesMode::Create,
            request(
                r#"{"budget_id":"budget-rows","max_budget":12.5,"soft_budget":0,"max_parallel_requests":4,"tpm_limit":100,"rpm_limit":60,"tpd_limit":1000,"model_max_budget":{"gpt-4o":{"max_budget":5,"budget_duration":"1d"}},"budget_duration":"1d"}"#,
            ),
            &clock.clock(),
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
        database.model_max_budget_type("budget-rows").await,
        "object"
    );

    let updated = admin_context
        .write(
            ValuesMode::Update,
            request(r#"{"budget_id":"budget-rows","soft_budget":null,"budget_duration":"1h"}"#),
            &clock.clock(),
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
        store.find_one("budget-rows").await.unwrap(),
        Some(updated.clone())
    );

    let other = admin_context
        .write(
            ValuesMode::Create,
            request(r#"{"budget_id":"budget-other","max_budget":0.5}"#),
            &clock.clock(),
        )
        .await
        .unwrap();
    assert_eq!(other.max_budget, Some(Decimal::new(5, 1)));
    let found = store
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

    let listed = store.list().await.unwrap();
    let mut listed_ids: Vec<&str> = listed
        .iter()
        .filter_map(|budget| budget.budget_id.as_deref())
        .collect();
    listed_ids.sort_unstable();
    let mut expected_ids = vec!["budget-other", "budget-rows", generated.as_str()];
    expected_ids.sort_unstable();
    assert_eq!(listed_ids, expected_ids);

    let deleted = admin_context
        .delete(delete_request(r#"{"id":"budget-other"}"#))
        .await
        .unwrap();
    assert_eq!(deleted.budget_id.as_deref(), Some("budget-other"));
    assert!(store.find_one("budget-other").await.unwrap().is_none());

    database.close().await;
}

#[tokio::test]
async fn postgres_budget_failures() {
    let database = Database::provision().await;
    let store = PostgresBudgetStore::new(Arc::clone(&database.store));
    let admin = caller(PROXY_ADMIN_ROLE);
    let context = BudgetContext {
        store: Some(&store),
        caller: &admin,
    };
    let clock = TestClock::new();

    let (status, body) = failure(
        context
            .write(
                ValuesMode::Create,
                request(r#"{"budget_id":"rejected","max_budget":-1}"#),
                &clock.clock(),
            )
            .await
            .unwrap_err(),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        rejection_text(&body),
        "max_budget must be a non-negative finite number. Received: -1"
    );
    assert!(store.find_one("rejected").await.unwrap().is_none());

    context
        .write(
            ValuesMode::Create,
            request(r#"{"budget_id":"kept","max_budget":1}"#),
            &clock.clock(),
        )
        .await
        .unwrap();
    let (status, body) = failure(
        context
            .write(
                ValuesMode::Create,
                request(r#"{"budget_id":"kept","max_budget":9}"#),
                &clock.clock(),
            )
            .await
            .unwrap_err(),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        rejection_text(&body),
        "Budget with id 'kept' already exists."
    );
    assert_eq!(
        store.find_one("kept").await.unwrap().unwrap().max_budget,
        Some(Decimal::new(1, 0))
    );

    assert!(store.delete("absent").await.unwrap().is_none());
    assert!(
        store
            .update("absent", values(r#"{"updated_by":"seed"}"#))
            .await
            .unwrap()
            .is_none()
    );

    context
        .write(
            ValuesMode::Create,
            request(r#"{"budget_id":"linked","max_budget":2}"#),
            &clock.clock(),
        )
        .await
        .unwrap();
    database
        .execute(
            r#"INSERT INTO "LiteLLM_OrganizationTable" ("organization_id","organization_alias","budget_id","created_by","updated_by") VALUES ('org-linked','linked','linked','seed','seed')"#,
        )
        .await;
    let error = store.delete("linked").await.unwrap_err();
    assert!(matches!(error, BudgetStoreError::Database { .. }));
    assert!(store.find_one("linked").await.unwrap().is_some());

    database
        .execute(r#"ALTER TABLE "LiteLLM_BudgetTable" DROP COLUMN "created_by" CASCADE"#)
        .await;
    let error = store.find_one("kept").await.unwrap_err();
    assert!(matches!(error, BudgetStoreError::Decode { .. }));

    database
        .execute(r#"DROP TABLE "LiteLLM_BudgetTable" CASCADE"#)
        .await;
    let error = store.list().await.unwrap_err();
    assert!(matches!(error, BudgetStoreError::Database { .. }));

    database.close().await;
}
