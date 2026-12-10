use std::collections::BTreeMap;

use betterlite_auth::model_budget_values::budget_config::BudgetRuntime;
use betterlite_server_base::key_fields::values::Amount;
use chrono::Utc;
use rust_decimal::Decimal;

use crate::user_info::error::DATABASE_NOT_CONNECTED_V2;
use crate::user_info::v2;

use super::support::{
    Failure, FakeStore, Hours, RecordingCache, auth, json, payload, request, team, user,
};

fn runtime(hours: &Hours) -> BudgetRuntime<'_> {
    BudgetRuntime {
        durations: hours,
        now: Utc::now(),
    }
}

#[tokio::test]
async fn v2_self_default() {
    let mut store = FakeStore::new();
    store
        .users
        .push(user(json!({"user_id": "u1", "spend": 3.5})));
    let caller = auth(Some("u1"), Some("internal_user"));
    let request = request(None, &caller);
    let hours = Hours;
    let response = v2::user_info_v2(
        Some(&store),
        None::<&RecordingCache>,
        runtime(&hours),
        &request,
    )
    .await
    .unwrap();
    assert_eq!(response.user_id, "u1");
    assert_eq!(response.spend, Amount(Decimal::new(35, 1)));
    assert_eq!(store.recorded(), vec![String::from("user_object:u1")]);
}

#[tokio::test]
async fn v2_admin_view() {
    let mut store = FakeStore::new();
    store.users.push(user(json!({"user_id": "u2"})));
    let caller = auth(Some("admin"), Some("proxy_admin"));
    let request = request(Some("u2"), &caller);
    let hours = Hours;
    let response = v2::user_info_v2(
        Some(&store),
        None::<&RecordingCache>,
        runtime(&hours),
        &request,
    )
    .await
    .unwrap();
    assert_eq!(response.user_id, "u2");
    assert_eq!(store.recorded(), vec![String::from("user_object:u2")]);
}

#[tokio::test]
async fn v2_team_admin_shared_team() {
    let mut store = FakeStore::new();
    store
        .users
        .push(user(json!({"user_id": "u1", "teams": ["t1"]})));
    store
        .users
        .push(user(json!({"user_id": "u2", "teams": ["t1"]})));
    store.teams.push(team(json!({
        "team_id": "t1",
        "members_with_roles": [{"user_id": "u1", "role": "admin"}]
    })));
    let caller = auth(Some("u1"), Some("internal_user"));
    let request = request(Some("u2"), &caller);
    let hours = Hours;
    let response = v2::user_info_v2(
        Some(&store),
        None::<&RecordingCache>,
        runtime(&hours),
        &request,
    )
    .await
    .unwrap();
    assert_eq!(response.user_id, "u2");
    assert_eq!(
        store.recorded(),
        vec![
            String::from("user:u1"),
            String::from("user_object:u2"),
            String::from("teams:t1"),
        ]
    );
}

#[tokio::test]
async fn v2_org_admin_not_sufficient() {
    let mut store = FakeStore::new();
    store
        .users
        .push(user(json!({"user_id": "u1", "teams": ["t1"]})));
    store
        .users
        .push(user(json!({"user_id": "u2", "teams": ["t1"]})));
    store.teams.push(team(json!({
        "team_id": "t1",
        "members_with_roles": [{"user_id": "u1", "role": "user"}]
    })));
    let caller = auth(Some("u1"), Some("org_admin"));
    let request = request(Some("u2"), &caller);
    let hours = Hours;
    let error = v2::user_info_v2(
        Some(&store),
        None::<&RecordingCache>,
        runtime(&hours),
        &request,
    )
    .await
    .unwrap_err();
    assert_eq!(error.to_string(), "User not found: u2");
    assert_eq!(error.http_status(), Some(404));
}

#[tokio::test]
async fn v2_missing_and_forbidden_equal() {
    let mut missing_store = FakeStore::new();
    missing_store
        .users
        .push(user(json!({"user_id": "u1", "teams": ["t1"]})));
    let caller = auth(Some("u1"), Some("internal_user"));
    let request = request(Some("u2"), &caller);
    let hours = Hours;
    let missing = v2::user_info_v2(
        Some(&missing_store),
        None::<&RecordingCache>,
        runtime(&hours),
        &request,
    )
    .await
    .unwrap_err();
    let mut forbidden_store = FakeStore::new();
    forbidden_store
        .users
        .push(user(json!({"user_id": "u1", "teams": ["t1"]})));
    forbidden_store
        .users
        .push(user(json!({"user_id": "u2", "teams": ["t1"]})));
    forbidden_store.teams.push(team(json!({
        "team_id": "t1",
        "members_with_roles": [{"user_id": "u1", "role": "user"}]
    })));
    let forbidden = v2::user_info_v2(
        Some(&forbidden_store),
        None::<&RecordingCache>,
        runtime(&hours),
        &request,
    )
    .await
    .unwrap_err();
    assert_eq!(missing.to_string(), "User not found: u2");
    assert_eq!(missing.to_string(), forbidden.to_string());
    assert_eq!(missing.http_status(), forbidden.http_status());
    assert_eq!(missing.proxy_exception(), forbidden.proxy_exception());
}

#[tokio::test]
async fn v2_unbound_400() {
    let store = FakeStore::new();
    let caller = auth(None, Some("internal_user"));
    let request = request(None, &caller);
    let hours = Hours;
    let error = v2::user_info_v2(
        Some(&store),
        None::<&RecordingCache>,
        runtime(&hours),
        &request,
    )
    .await
    .unwrap_err();
    assert_eq!(
        error.to_string(),
        "user_id is required. Either pass it as a query parameter or authenticate with a user-bound key."
    );
    assert_eq!(error.http_status(), Some(400));
    assert_eq!(error.proxy_exception().code, "400");
    assert!(store.recorded().is_empty());
}

#[tokio::test]
async fn v2_database_first() {
    let caller = auth(None, Some("internal_user"));
    let request = request(None, &caller);
    let hours = Hours;
    let error = v2::user_info_v2(
        None::<&FakeStore>,
        None::<&RecordingCache>,
        runtime(&hours),
        &request,
    )
    .await
    .unwrap_err();
    assert_eq!(error.to_string(), DATABASE_NOT_CONNECTED_V2);
    assert_eq!(error.http_status(), Some(500));
    assert_eq!(error.proxy_exception().code, "500");
}

#[tokio::test]
async fn v2_db_failure_500() {
    let mut store = FakeStore::new();
    store.users.push(user(json!({"user_id": "u2"})));
    store.failures.push(Failure::ObjectPermission);
    let caller = auth(Some("admin"), Some("proxy_admin"));
    let request = request(Some("u2"), &caller);
    let hours = Hours;
    let error = v2::user_info_v2(
        Some(&store),
        None::<&RecordingCache>,
        runtime(&hours),
        &request,
    )
    .await
    .unwrap_err();
    assert_eq!(error.to_string(), "a stored row cannot be decoded");
    assert_eq!(error.http_status(), None);
    assert_eq!(error.proxy_exception().code, "500");
}

#[tokio::test]
async fn v2_projection_defaults() {
    let mut store = FakeStore::new();
    store.users.push(user(json!({"user_id": "u2"})));
    let caller = auth(Some("admin"), Some("proxy_admin"));
    let request = request(Some("u2"), &caller);
    let hours = Hours;
    let response = v2::user_info_v2(
        Some(&store),
        None::<&RecordingCache>,
        runtime(&hours),
        &request,
    )
    .await
    .unwrap();
    assert_eq!(response.user_id, "u2");
    assert_eq!(response.user_email, None);
    assert_eq!(response.user_alias, None);
    assert_eq!(response.user_role, None);
    assert_eq!(response.spend, Amount(Decimal::ZERO));
    assert_eq!(response.max_budget, None);
    assert!(response.models.is_empty());
    assert_eq!(response.budget_duration, None);
    assert_eq!(response.budget_reset_at, None);
    assert_eq!(response.metadata, None);
    assert_eq!(response.created_at, None);
    assert_eq!(response.updated_at, None);
    assert_eq!(response.sso_user_id, None);
    assert!(response.teams.is_empty());
    assert_eq!(response.object_permission, None);
    assert_eq!(response.model_max_budget, Some(payload(json!({}))));
    assert_eq!(response.model_max_budget_usage, Some(BTreeMap::new()));
    let value = serde_json::to_value(&response).unwrap();
    assert_eq!(value["spend"], json!(0.0));
    assert_eq!(value["models"], json!([]));
    assert_eq!(value["model_max_budget"], json!({}));
}

#[tokio::test]
async fn v2_models_projection() {
    let mut store = FakeStore::new();
    store.users.push(user(json!({
        "user_id": "u1",
        "models": ["gpt-4", "claude-3"]
    })));
    let caller = auth(Some("u1"), Some("internal_user"));
    let request = request(None, &caller);
    let hours = Hours;
    let response = v2::user_info_v2(
        Some(&store),
        None::<&RecordingCache>,
        runtime(&hours),
        &request,
    )
    .await
    .unwrap();
    assert_eq!(
        response.models,
        vec![String::from("gpt-4"), String::from("claude-3")]
    );
}

#[tokio::test]
async fn v2_non_string_model_rejected() {
    let mut store = FakeStore::new();
    store
        .users
        .push(user(json!({"user_id": "u1", "models": [7]})));
    let caller = auth(Some("u1"), Some("internal_user"));
    let request = request(None, &caller);
    let hours = Hours;
    let error = v2::user_info_v2(
        Some(&store),
        None::<&RecordingCache>,
        runtime(&hours),
        &request,
    )
    .await
    .unwrap_err();
    assert_eq!(error.to_string(), "the stored user models are not strings");
}

#[tokio::test]
async fn v2_reset_counter_not_history() {
    let mut store = FakeStore::new();
    let record = user(json!({
        "user_id": "u2",
        "spend": 7.5,
        "budget_reset_at": "2026-01-02T03:04:05Z",
        "created_at": "2025-01-01T00:00:00Z",
        "updated_at": "2025-02-01T00:00:00Z"
    }));
    let reset = record.budget_reset_at;
    let created = record.created_at;
    let updated = record.updated_at;
    store.users.push(record);
    let caller = auth(Some("admin"), Some("proxy_admin"));
    let request = request(Some("u2"), &caller);
    let hours = Hours;
    let response = v2::user_info_v2(
        Some(&store),
        None::<&RecordingCache>,
        runtime(&hours),
        &request,
    )
    .await
    .unwrap();
    assert_eq!(response.spend, Amount(Decimal::new(75, 1)));
    assert_eq!(response.budget_reset_at, reset);
    assert_eq!(response.created_at, created);
    assert_eq!(response.updated_at, updated);
    assert_ne!(response.created_at, response.budget_reset_at);
}
