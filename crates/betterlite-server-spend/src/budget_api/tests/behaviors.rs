use axum::http::StatusCode;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_error::proxy_error_types::common::CommonProxyErrors;
use betterlite_server_base::caller_identity::PROXY_ADMIN_ROLE;
use betterlite_server_management::proxy_request_contracts::budget::BudgetRequest;
use rstest::rstest;
use rust_decimal::Decimal;

use crate::budget_api::caller::Caller;
use crate::budget_api::error::NO_DB_CONNECTED;
use crate::budget_api::row::BudgetRow;
use crate::budget_api::service::BudgetContext;
use crate::budget_api::values::ValuesMode;

use super::support::{
    ADMIN_VIEWER_ROLE, CreateFailure, FakeStore, INTERNAL_USER_ROLE, TestClock, caller,
    delete_request, failure, internal_error_body, json, json_value, rejection_text, request, row,
    serialized, values,
};

const DB_NOT_CONNECTED: &str = CommonProxyErrors::DbNotConnectedError.as_str();
const NOT_ALLOWED_ACCESS: &str = CommonProxyErrors::NotAllowedAccess.as_str();

const SETTINGS_FIELDS: [&str; 8] = [
    "max_budget",
    "soft_budget",
    "max_parallel_requests",
    "tpm_limit",
    "rpm_limit",
    "tpd_limit",
    "budget_duration",
    "model_max_budget",
];
#[tokio::test]
async fn create_writes_only_the_set_fields() {
    let store = FakeStore::default().returning(row("b1"));
    let admin = caller(PROXY_ADMIN_ROLE);
    let context = BudgetContext {
        store: Some(&store),
        caller: &admin,
    };
    let clock = TestClock::new();
    let created = context
        .write(
            ValuesMode::Create,
            request(r#"{"budget_id":"b1","max_budget":12.5,"budget_duration":"1h"}"#),
            &clock.clock(),
        )
        .await
        .unwrap();
    assert_eq!(created, row("b1"));
    assert_eq!(
        store.created(),
        vec![values(
            r#"{"budget_duration":"1h","budget_id":"b1","budget_reset_at":"2030-01-01T01:00:00Z","created_by":"admin-user","max_budget":12.5,"updated_by":"admin-user"}"#
        )]
    );
}

#[tokio::test]
async fn create_derives_a_hourly_reset() {
    let store = FakeStore::default().returning(row("b1"));
    let admin = caller(PROXY_ADMIN_ROLE);
    let context = BudgetContext {
        store: Some(&store),
        caller: &admin,
    };
    let clock = TestClock::new();
    context
        .write(
            ValuesMode::Create,
            request(r#"{"budget_id":"b1","budget_duration":"1h"}"#),
            &clock.clock(),
        )
        .await
        .unwrap();
    assert_eq!(
        store.created()[0].get("budget_reset_at"),
        Some(&JsonData::String(String::from("2030-01-01T01:00:00Z")))
    );
}

#[tokio::test]
async fn create_derives_the_reset_for_an_explicit_null() {
    let store = FakeStore::default().returning(row("b1"));
    let admin = caller(PROXY_ADMIN_ROLE);
    let context = BudgetContext {
        store: Some(&store),
        caller: &admin,
    };
    let clock = TestClock::new();
    context
        .write(
            ValuesMode::Create,
            request(r#"{"budget_id":"b1","budget_duration":"1h","budget_reset_at":null}"#),
            &clock.clock(),
        )
        .await
        .unwrap();
    assert_eq!(
        store.created()[0].get("budget_reset_at"),
        Some(&JsonData::String(String::from("2030-01-01T01:00:00Z")))
    );
}

#[tokio::test]
async fn create_derives_the_next_midnight_for_a_day_duration() {
    let store = FakeStore::default().returning(row("b1"));
    let admin = caller(PROXY_ADMIN_ROLE);
    let context = BudgetContext {
        store: Some(&store),
        caller: &admin,
    };
    let clock = TestClock::new();
    context
        .write(
            ValuesMode::Create,
            request(r#"{"budget_id":"b1","budget_duration":"1d"}"#),
            &clock.clock(),
        )
        .await
        .unwrap();
    assert_eq!(
        store.created()[0].get("budget_reset_at"),
        Some(&JsonData::String(String::from("2030-01-02T00:00:00Z")))
    );
}

#[tokio::test]
async fn create_keeps_an_explicit_reset_time() {
    let store = FakeStore::default().returning(row("b1"));
    let admin = caller(PROXY_ADMIN_ROLE);
    let context = BudgetContext {
        store: Some(&store),
        caller: &admin,
    };
    let clock = TestClock::new();
    context
        .write(ValuesMode::Create,
            request(r#"{"budget_id":"b1","budget_duration":"1h","budget_reset_at":"2031-05-06T07:08:09Z"}"#),
            &clock.clock(),
        )
        .await
        .unwrap();
    assert_eq!(
        store.created()[0].get("budget_reset_at"),
        Some(&JsonData::String(String::from("2031-05-06T07:08:09Z")))
    );
}

#[tokio::test]
async fn create_keeps_zero_and_an_empty_model_budget() {
    let store = FakeStore::default().returning(row("b1"));
    let admin = caller(PROXY_ADMIN_ROLE);
    let context = BudgetContext {
        store: Some(&store),
        caller: &admin,
    };
    let clock = TestClock::new();
    context
        .write(
            ValuesMode::Create,
            request(r#"{"budget_id":"b1","max_budget":0,"soft_budget":0,"model_max_budget":{}}"#),
            &clock.clock(),
        )
        .await
        .unwrap();
    assert_eq!(
        store.created(),
        vec![values(
            r#"{"budget_id":"b1","created_by":"admin-user","max_budget":0,"model_max_budget":{},"soft_budget":0,"updated_by":"admin-user"}"#
        )]
    );
}

#[tokio::test]
async fn create_falls_back_to_the_admin_name_for_an_anonymous_actor() {
    let store = FakeStore::default().returning(row("b1"));
    let anonymous = Caller {
        user_id: None,
        user_role: Some(String::from(PROXY_ADMIN_ROLE)),
        admin_view: true,
    };
    let context = BudgetContext {
        store: Some(&store),
        caller: &anonymous,
    };
    let clock = TestClock::new();
    context
        .write(
            ValuesMode::Create,
            request(r#"{"budget_id":"b1"}"#),
            &clock.clock(),
        )
        .await
        .unwrap();
    assert_eq!(
        store.created(),
        vec![values(
            r#"{"budget_id":"b1","created_by":"default_user_id","updated_by":"default_user_id"}"#
        )]
    );
}

#[tokio::test]
async fn create_rejects_a_duplicate_id() {
    let store = FakeStore::default()
        .returning(row("b1"))
        .failing(CreateFailure::Duplicate);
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
                request(r#"{"budget_id":"taken"}"#),
                &clock.clock(),
            )
            .await
            .unwrap_err(),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        rejection_text(&body),
        "Budget with id 'taken' already exists."
    );
}

#[tokio::test]
async fn create_rejects_a_duplicate_without_an_id() {
    let store = FakeStore::default()
        .returning(row("b1"))
        .failing(CreateFailure::Duplicate);
    let admin = caller(PROXY_ADMIN_ROLE);
    let context = BudgetContext {
        store: Some(&store),
        caller: &admin,
    };
    let clock = TestClock::new();
    let (_, body) = failure(
        context
            .write(ValuesMode::Create, request("{}"), &clock.clock())
            .await
            .unwrap_err(),
    )
    .await;
    assert_eq!(
        rejection_text(&body),
        "Budget with id 'None' already exists."
    );
}

#[tokio::test]
async fn create_reports_a_database_error_as_an_internal_error() {
    let store = FakeStore::default()
        .returning(row("b1"))
        .failing(CreateFailure::Database);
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
                request(r#"{"budget_id":"b1"}"#),
                &clock.clock(),
            )
            .await
            .unwrap_err(),
    )
    .await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(body, internal_error_body());
}

#[tokio::test]
async fn create_requires_a_database_before_validation() {
    let admin = caller(PROXY_ADMIN_ROLE);
    let context = BudgetContext {
        store: None,
        caller: &admin,
    };
    let clock = TestClock::new();
    let (status, body) = failure(
        context
            .write(
                ValuesMode::Create,
                request(r#"{"budget_id":"b1","max_budget":-1}"#),
                &clock.clock(),
            )
            .await
            .unwrap_err(),
    )
    .await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(rejection_text(&body), DB_NOT_CONNECTED);
}

#[tokio::test]
async fn create_rejects_a_negative_max_budget() {
    let store = FakeStore::default().returning(row("b1"));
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
                request(r#"{"budget_id":"b1","max_budget":-1}"#),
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
    assert!(store.created().is_empty());
}

#[tokio::test]
async fn create_rejects_an_invalid_duration() {
    let store = FakeStore::default().returning(row("b1"));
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
                request(r#"{"budget_id":"b1","budget_duration":"abc"}"#),
                &clock.clock(),
            )
            .await
            .unwrap_err(),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        rejection_text(&body),
        "invalid budget_duration: use a format like '1h', '24h', '7d', or '30d'"
    );
    assert!(store.created().is_empty());
}

#[tokio::test]
async fn create_rejects_an_invalid_model_budget() {
    let store = FakeStore::default().returning(row("b1"));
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
                request(r#"{"budget_id":"b1","model_max_budget":{"gpt-4o":{"tpm_limit":"many"}}}"#),
                &clock.clock(),
            )
            .await
            .unwrap_err(),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        rejection_text(&body),
        "Invalid model_max_budget: gpt-4o.tpm_limit must be an integer. Example of valid model_max_budget: https://docs.litellm.ai/docs/proxy/users"
    );
    assert!(store.created().is_empty());
}

#[tokio::test]
async fn update_requires_a_budget_id() {
    let store = FakeStore::default().returning(row("b1"));
    let admin = caller(PROXY_ADMIN_ROLE);
    let context = BudgetContext {
        store: Some(&store),
        caller: &admin,
    };
    let clock = TestClock::new();
    let (status, body) = failure(
        context
            .write(
                ValuesMode::Update,
                request(r#"{"max_budget":1}"#),
                &clock.clock(),
            )
            .await
            .unwrap_err(),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(rejection_text(&body), "budget_id is required");
    assert!(store.updated().is_empty());
}

#[tokio::test]
async fn update_writes_only_the_supplied_fields() {
    let store = FakeStore::default().returning(row("b1"));
    let admin = caller(PROXY_ADMIN_ROLE);
    let context = BudgetContext {
        store: Some(&store),
        caller: &admin,
    };
    let clock = TestClock::new();
    let updated = context
        .write(
            ValuesMode::Update,
            request(r#"{"budget_id":"b1","max_budget":5}"#),
            &clock.clock(),
        )
        .await
        .unwrap();
    assert_eq!(updated, row("b1"));
    assert_eq!(
        store.updated(),
        vec![(
            String::from("b1"),
            values(r#"{"budget_id":"b1","max_budget":5,"updated_by":"admin-user"}"#)
        )]
    );
}

#[tokio::test]
async fn update_writes_updated_by_for_an_empty_patch() {
    let store = FakeStore::default().returning(row("b1"));
    let admin = caller(PROXY_ADMIN_ROLE);
    let context = BudgetContext {
        store: Some(&store),
        caller: &admin,
    };
    let clock = TestClock::new();
    context
        .write(
            ValuesMode::Update,
            request(r#"{"budget_id":"b1"}"#),
            &clock.clock(),
        )
        .await
        .unwrap();
    assert_eq!(
        store.updated(),
        vec![(
            String::from("b1"),
            values(r#"{"budget_id":"b1","updated_by":"admin-user"}"#)
        )]
    );
}

#[tokio::test]
async fn update_writes_explicit_nulls_and_zeros() {
    let store = FakeStore::default().returning(row("b1"));
    let admin = caller(PROXY_ADMIN_ROLE);
    let context = BudgetContext {
        store: Some(&store),
        caller: &admin,
    };
    let clock = TestClock::new();
    context
        .write(
            ValuesMode::Update,
            request(r#"{"budget_id":"b1","max_budget":null,"soft_budget":0}"#),
            &clock.clock(),
        )
        .await
        .unwrap();
    assert_eq!(
        store.updated(),
        vec![(
            String::from("b1"),
            values(
                r#"{"budget_id":"b1","max_budget":null,"soft_budget":0,"updated_by":"admin-user"}"#
            )
        )]
    );
}

#[tokio::test]
async fn update_recomputes_the_reset_for_a_new_duration() {
    let store = FakeStore::default().returning(row("b1"));
    let admin = caller(PROXY_ADMIN_ROLE);
    let context = BudgetContext {
        store: Some(&store),
        caller: &admin,
    };
    let clock = TestClock::new();
    context
        .write(
            ValuesMode::Update,
            request(r#"{"budget_id":"b1","budget_duration":"1h"}"#),
            &clock.clock(),
        )
        .await
        .unwrap();
    assert_eq!(
        store.updated()[0].1.get("budget_reset_at"),
        Some(&JsonData::String(String::from("2030-01-01T01:00:00Z")))
    );
}

#[tokio::test]
async fn update_clears_the_reset_when_the_duration_is_cleared() {
    let store = FakeStore::default().returning(row("b1"));
    let admin = caller(PROXY_ADMIN_ROLE);
    let context = BudgetContext {
        store: Some(&store),
        caller: &admin,
    };
    let clock = TestClock::new();
    context
        .write(
            ValuesMode::Update,
            request(r#"{"budget_id":"b1","budget_duration":null}"#),
            &clock.clock(),
        )
        .await
        .unwrap();
    assert_eq!(
        store.updated()[0].1.get("budget_reset_at"),
        Some(&JsonData::Null)
    );
    assert_eq!(
        store.updated()[0].1.get("budget_duration"),
        Some(&JsonData::Null)
    );
}

#[tokio::test]
async fn update_keeps_an_explicit_reset_null() {
    let store = FakeStore::default().returning(row("b1"));
    let admin = caller(PROXY_ADMIN_ROLE);
    let context = BudgetContext {
        store: Some(&store),
        caller: &admin,
    };
    let clock = TestClock::new();
    context
        .write(
            ValuesMode::Update,
            request(r#"{"budget_id":"b1","budget_duration":"1h","budget_reset_at":null}"#),
            &clock.clock(),
        )
        .await
        .unwrap();
    assert_eq!(
        store.updated()[0].1.get("budget_reset_at"),
        Some(&JsonData::Null)
    );
}

#[tokio::test]
async fn update_keeps_an_explicit_reset_time() {
    let store = FakeStore::default().returning(row("b1"));
    let admin = caller(PROXY_ADMIN_ROLE);
    let context = BudgetContext {
        store: Some(&store),
        caller: &admin,
    };
    let clock = TestClock::new();
    context
        .write(
            ValuesMode::Update,
            request(r#"{"budget_id":"b1","budget_reset_at":"2031-05-06T07:08:09Z"}"#),
            &clock.clock(),
        )
        .await
        .unwrap();
    assert_eq!(
        store.updated()[0].1.get("budget_reset_at"),
        Some(&JsonData::String(String::from("2031-05-06T07:08:09Z")))
    );
}

#[tokio::test]
async fn update_rejects_a_negative_soft_budget() {
    let store = FakeStore::default().returning(row("b1"));
    let admin = caller(PROXY_ADMIN_ROLE);
    let context = BudgetContext {
        store: Some(&store),
        caller: &admin,
    };
    let clock = TestClock::new();
    let (status, body) = failure(
        context
            .write(
                ValuesMode::Update,
                request(r#"{"budget_id":"b1","soft_budget":-2.5}"#),
                &clock.clock(),
            )
            .await
            .unwrap_err(),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        rejection_text(&body),
        "soft_budget must be a non-negative finite number. Received: -2.5"
    );
    assert!(store.updated().is_empty());
}

#[tokio::test]
async fn update_reports_a_missing_row_as_an_internal_error() {
    let store = FakeStore::default().returning(row("b1")).missing(true);
    let admin = caller(PROXY_ADMIN_ROLE);
    let context = BudgetContext {
        store: Some(&store),
        caller: &admin,
    };
    let clock = TestClock::new();
    let (status, body) = failure(
        context
            .write(
                ValuesMode::Update,
                request(r#"{"budget_id":"b1","max_budget":1}"#),
                &clock.clock(),
            )
            .await
            .unwrap_err(),
    )
    .await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(body, internal_error_body());
}

#[tokio::test]
async fn update_requires_a_database_first() {
    let admin = caller(PROXY_ADMIN_ROLE);
    let context = BudgetContext {
        store: None,
        caller: &admin,
    };
    let clock = TestClock::new();
    let (status, body) = failure(
        context
            .write(
                ValuesMode::Update,
                request(r#"{"max_budget":1}"#),
                &clock.clock(),
            )
            .await
            .unwrap_err(),
    )
    .await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(rejection_text(&body), DB_NOT_CONNECTED);
}

#[tokio::test]
async fn info_returns_the_requested_rows_once() {
    let store = FakeStore::default().finding(vec![row("b1"), row("b2")]);
    let admin = caller(INTERNAL_USER_ROLE);
    let context = BudgetContext {
        store: Some(&store),
        caller: &admin,
    };
    let found = context
        .info(BudgetRequest::from_value(&json_value(r#"{"budgets":["b2","b1","b1"]}"#)).unwrap())
        .await
        .unwrap();
    let mut ids: Vec<&str> = found
        .iter()
        .filter_map(|budget| budget.budget_id.as_deref())
        .collect();
    ids.sort_unstable();
    assert_eq!(ids, vec!["b1", "b2"]);
}

#[tokio::test]
async fn info_rejects_an_empty_list() {
    let store = FakeStore::default();
    let admin = caller(INTERNAL_USER_ROLE);
    let context = BudgetContext {
        store: Some(&store),
        caller: &admin,
    };
    let (status, body) = failure(
        context
            .info(BudgetRequest::from_value(&json_value(r#"{"budgets":[]}"#)).unwrap())
            .await
            .unwrap_err(),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        rejection_text(&body),
        "Specify list of budget id's to query. Passed in=[]"
    );
}

#[tokio::test]
async fn info_requires_a_database() {
    let admin = caller(INTERNAL_USER_ROLE);
    let context = BudgetContext {
        store: None,
        caller: &admin,
    };
    let (status, body) = failure(
        context
            .info(BudgetRequest::from_value(&json_value(r#"{"budgets":["b1"]}"#)).unwrap())
            .await
            .unwrap_err(),
    )
    .await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(rejection_text(&body), NO_DB_CONNECTED);
}

fn stored_budget() -> BudgetRow {
    BudgetRow {
        max_budget: Some(Decimal::new(55, 1)),
        soft_budget: Some(Decimal::new(0, 0)),
        max_parallel_requests: Some(4),
        tpm_limit: Some(100),
        rpm_limit: Some(60),
        tpd_limit: Some(1000),
        model_max_budget: Some(json(r#"{"gpt-4o":{"max_budget":5}}"#)),
        budget_duration: Some(String::from("1d")),
        ..row("b1")
    }
}

#[tokio::test]
async fn settings_describes_a_stored_budget() {
    let store = FakeStore::default().finding(vec![stored_budget()]);
    let viewer = caller(ADMIN_VIEWER_ROLE);
    let context = BudgetContext {
        store: Some(&store),
        caller: &viewer,
    };
    let descriptors = context.settings("b1").await.unwrap();
    assert_eq!(
        serialized(&descriptors),
        json(
            r#"[
                {"field_name":"max_budget","field_type":"Float","field_description":"Requests will fail if this budget (in USD) is exceeded.","field_value":5.5,"stored_in_db":true,"field_default_value":null,"premium_field":false,"nested_fields":null,"field_options":null,"field_tab":null,"source":"unset","editable":true},
                {"field_name":"soft_budget","field_type":"Float","field_description":"Requests will NOT fail if this is exceeded. Will fire alerting though.","field_value":0.0,"stored_in_db":true,"field_default_value":null,"premium_field":false,"nested_fields":null,"field_options":null,"field_tab":null,"source":"unset","editable":true},
                {"field_name":"max_parallel_requests","field_type":"Integer","field_description":"Max concurrent requests allowed for this budget id.","field_value":4,"stored_in_db":true,"field_default_value":null,"premium_field":false,"nested_fields":null,"field_options":null,"field_tab":null,"source":"unset","editable":true},
                {"field_name":"tpm_limit","field_type":"Integer","field_description":"Max tokens per minute, allowed for this budget id.","field_value":100,"stored_in_db":true,"field_default_value":null,"premium_field":false,"nested_fields":null,"field_options":null,"field_tab":null,"source":"unset","editable":true},
                {"field_name":"rpm_limit","field_type":"Integer","field_description":"Max requests per minute, allowed for this budget id.","field_value":60,"stored_in_db":true,"field_default_value":null,"premium_field":false,"nested_fields":null,"field_options":null,"field_tab":null,"source":"unset","editable":true},
                {"field_name":"tpd_limit","field_type":"Integer","field_description":"Max tokens per day, charged by batch submissions, allowed for this budget id.","field_value":1000,"stored_in_db":true,"field_default_value":null,"premium_field":false,"nested_fields":null,"field_options":null,"field_tab":null,"source":"unset","editable":true},
                {"field_name":"budget_duration","field_type":"String","field_description":"Max duration budget should be set for (e.g. '1hr', '1d', '28d')","field_value":"1d","stored_in_db":true,"field_default_value":null,"premium_field":false,"nested_fields":null,"field_options":null,"field_tab":null,"source":"unset","editable":true},
                {"field_name":"model_max_budget","field_type":"Object","field_description":"Max budget for each model (e.g. {'gpt-4o': {'max_budget': '0.0000001', 'budget_duration': '1d', 'tpm_limit': 1000, 'rpm_limit': 1000}})","field_value":{"gpt-4o":{"max_budget":5}},"stored_in_db":true,"field_default_value":null,"premium_field":false,"nested_fields":null,"field_options":null,"field_tab":null,"source":"unset","editable":true}
            ]"#
        )
    );
}

#[tokio::test]
async fn settings_returns_nulls_for_an_unknown_budget() {
    let store = FakeStore::default();
    let viewer = caller(ADMIN_VIEWER_ROLE);
    let context = BudgetContext {
        store: Some(&store),
        caller: &viewer,
    };
    let descriptors = context.settings("absent").await.unwrap();
    let names: Vec<&str> = descriptors
        .iter()
        .map(|descriptor| descriptor.field_name)
        .collect();
    assert_eq!(names, SETTINGS_FIELDS);
    assert!(
        descriptors
            .iter()
            .all(|descriptor| descriptor.field_value == JsonData::Null)
    );
    assert!(
        descriptors
            .iter()
            .all(|descriptor| descriptor.stored_in_db.0 && descriptor.editable.0)
    );
}

#[tokio::test]
async fn settings_rejects_a_caller_without_admin_view() {
    let store = FakeStore::default().finding(vec![stored_budget()]);
    let user = caller(INTERNAL_USER_ROLE);
    let context = BudgetContext {
        store: Some(&store),
        caller: &user,
    };
    let (status, body) = failure(context.settings("b1").await.unwrap_err()).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        rejection_text(&body),
        format!("{NOT_ALLOWED_ACCESS}, your role=internal_user")
    );
}

#[tokio::test]
async fn settings_requires_a_database() {
    let user = caller(INTERNAL_USER_ROLE);
    let context = BudgetContext {
        store: None,
        caller: &user,
    };
    let (status, body) = failure(context.settings("b1").await.unwrap_err()).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(rejection_text(&body), DB_NOT_CONNECTED);
}

#[tokio::test]
async fn list_returns_every_row() {
    let store = FakeStore::default().finding(vec![row("b1"), row("b2")]);
    let viewer = caller(ADMIN_VIEWER_ROLE);
    let context = BudgetContext {
        store: Some(&store),
        caller: &viewer,
    };
    let listed = context.list().await.unwrap();
    assert_eq!(listed, vec![row("b1"), row("b2")]);
}

#[tokio::test]
async fn list_rejects_a_caller_without_admin_view() {
    let store = FakeStore::default().finding(vec![row("b1")]);
    let user = caller(INTERNAL_USER_ROLE);
    let context = BudgetContext {
        store: Some(&store),
        caller: &user,
    };
    let (status, body) = failure(context.list().await.unwrap_err()).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        rejection_text(&body),
        format!("{NOT_ALLOWED_ACCESS}, your role=internal_user")
    );
}

#[tokio::test]
async fn list_requires_a_database() {
    let user = caller(INTERNAL_USER_ROLE);
    let context = BudgetContext {
        store: None,
        caller: &user,
    };
    let (status, body) = failure(context.list().await.unwrap_err()).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(rejection_text(&body), DB_NOT_CONNECTED);
}

#[tokio::test]
async fn delete_returns_the_deleted_row() {
    let store = FakeStore::default().returning(row("b1"));
    let admin = caller(PROXY_ADMIN_ROLE);
    let context = BudgetContext {
        store: Some(&store),
        caller: &admin,
    };
    let deleted = context
        .delete(delete_request(r#"{"id":"b1"}"#))
        .await
        .unwrap();
    assert_eq!(deleted, row("b1"));
    assert_eq!(store.deleted(), vec![String::from("b1")]);
}

#[tokio::test]
async fn delete_rejects_a_non_proxy_admin() {
    let store = FakeStore::default().returning(row("b1"));
    let viewer = caller(ADMIN_VIEWER_ROLE);
    let context = BudgetContext {
        store: Some(&store),
        caller: &viewer,
    };
    let (status, body) = failure(
        context
            .delete(delete_request(r#"{"id":"b1"}"#))
            .await
            .unwrap_err(),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        rejection_text(&body),
        format!("{NOT_ALLOWED_ACCESS}, your role=proxy_admin_viewer")
    );
    assert!(store.deleted().is_empty());
}

#[tokio::test]
async fn delete_requires_a_database_before_the_role_check() {
    let user = caller(INTERNAL_USER_ROLE);
    let context = BudgetContext {
        store: None,
        caller: &user,
    };
    let (status, body) = failure(
        context
            .delete(delete_request(r#"{"id":"b1"}"#))
            .await
            .unwrap_err(),
    )
    .await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(rejection_text(&body), DB_NOT_CONNECTED);
}

#[tokio::test]
async fn delete_reports_a_missing_row_as_an_internal_error() {
    let store = FakeStore::default().returning(row("b1")).missing(true);
    let admin = caller(PROXY_ADMIN_ROLE);
    let context = BudgetContext {
        store: Some(&store),
        caller: &admin,
    };
    let (status, body) = failure(
        context
            .delete(delete_request(r#"{"id":"absent"}"#))
            .await
            .unwrap_err(),
    )
    .await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(body, internal_error_body());
}

#[rstest]
#[case::organization("organization")]
#[case::projects("projects")]
#[case::keys("keys")]
#[case::end_users("end_users")]
#[case::tags("tags")]
#[case::model_access_groups("model_access_groups")]
#[case::team_membership("team_membership")]
#[case::organization_membership("organization_membership")]
fn a_serialized_row_carries_the_unloaded_relations_as_nulls(#[case] relation: &str) {
    let fields = values(&serde_json::to_string(&row("b1")).unwrap());
    assert_eq!(fields.get(relation), Some(&JsonData::Null));
}

#[tokio::test]
async fn stored_row_keeps_the_model_budget_json() {
    let object = BudgetRow::decode_row(
        r#"{"budget_id":"b1","max_budget":1.25,"model_max_budget":{"gpt-4o":{}},"allowed_models":[],"budget_reset_at":"2030-01-01T01:00:00.123456+00:00","temp_budget_increase":null,"temp_budget_expiry":null,"created_at":"2030-01-01T00:00:00+00:00","created_by":"seed","updated_at":"2030-01-01T00:00:00.5+00:00","updated_by":"seed"}"#,
    )
    .unwrap();
    assert_eq!(object.model_max_budget, Some(json(r#"{"gpt-4o":{}}"#)));
    assert_eq!(object.max_budget, Some(Decimal::new(125, 2)));
    assert_eq!(
        object.budget_reset_at.as_deref(),
        Some("2030-01-01T01:00:00.123456Z")
    );
    assert_eq!(object.created_at, "2030-01-01T00:00:00Z");
    assert_eq!(object.updated_at, "2030-01-01T00:00:00.500000Z");

    let text = BudgetRow::decode_row(
        r#"{"budget_id":"b1","model_max_budget":"{\"gpt-4o\": {}}","created_at":"2030-01-01T00:00:00+00:00","created_by":"seed","updated_at":"2030-01-01T00:00:00+00:00","updated_by":"seed"}"#,
    )
    .unwrap();
    assert_eq!(
        text.model_max_budget,
        Some(JsonData::String(String::from(r#"{"gpt-4o": {}}"#)))
    );
}
