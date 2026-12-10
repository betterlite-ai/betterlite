use betterlite_auth::model_budget_values::budget_config::BudgetRuntime;
use chrono::Utc;
use serde_json::json;

use crate::user_info::admin::redacted_results_summary;
use crate::user_info::error::UserInfoStoreError;
use crate::user_info::source::{AdminRows, decode_admin_rows};
use crate::user_info::v1;

use super::support::{
    FakeStore, FakeTeams, Hours, RecordingCache, auth, json_data, key, request, team, user,
};

fn runtime(hours: &Hours) -> BudgetRuntime<'_> {
    BudgetRuntime {
        durations: hours,
        now: Utc::now(),
    }
}

fn admin_rows() -> AdminRows {
    AdminRows {
        teams: vec![
            team(json!({"team_id": "t2", "team_alias": "beta"})),
            team(json!({"team_id": "t1", "team_alias": "alpha"})),
        ],
        keys: vec![
            key(json!({"token": "hash-1", "user_id": "u1", "team_id": "t1"})),
            key(json!({"token": "hash-2", "user_id": "u1"})),
            key(json!({"token": "hash-ui", "user_id": "admin", "team_id": "litellm-dashboard"})),
        ],
    }
}

#[tokio::test]
async fn admin_global_projection() {
    let mut store = FakeStore::new();
    store.admin = admin_rows();
    store.users.push(user(json!({
        "user_id": "admin",
        "metadata": {"scim_roles": ["r"], "team": "core"},
        "password": "s3cret",
    })));
    let teams = FakeTeams::listed(Vec::new());
    let caller = auth(Some("admin"), Some("proxy_admin"));
    let request = request(None, &caller);
    let hours = Hours;
    let response = v1::user_info(
        Some(&store),
        &teams,
        None::<&RecordingCache>,
        runtime(&hours),
        &request,
    )
    .await
    .unwrap();
    assert_eq!(response.user_id.as_deref(), Some("admin"));
    assert!(teams.requested().is_empty());
    assert_eq!(response.teams.len(), 2);
    assert_eq!(response.teams[0]["team_id"], json!("t1"));
    assert_eq!(response.teams[1]["team_id"], json!("t2"));
    assert_eq!(response.keys.len(), 2);
    assert_eq!(response.keys[0]["team_alias"], json!("alpha"));
    assert_eq!(response.keys[1]["team_alias"], json!("None"));
    let payload = response.user_info.unwrap();
    assert!(payload.0.get("password").is_none());
    let metadata = payload.0.get("metadata").unwrap();
    assert_eq!(
        serde_json::to_value(metadata).unwrap(),
        json!({"scim_roles": ["r"], "team": "core"})
    );
    assert_eq!(
        store.recorded(),
        vec![String::from("admin"), String::from("user:admin")]
    );
}

#[tokio::test]
async fn admin_empty_aggregates() {
    let store = FakeStore::new();
    let teams = FakeTeams::listed(Vec::new());
    let caller = auth(Some("admin"), Some("proxy_admin"));
    let request = request(None, &caller);
    let hours = Hours;
    let response = v1::user_info(
        Some(&store),
        &teams,
        None::<&RecordingCache>,
        runtime(&hours),
        &request,
    )
    .await
    .unwrap();
    assert_eq!(response.user_id.as_deref(), Some("admin"));
    assert!(response.user_info.is_none());
    assert!(response.keys.is_empty());
    assert!(response.teams.is_empty());
    assert_eq!(
        store.recorded(),
        vec![String::from("admin"), String::from("user:admin")]
    );
}

#[test]
fn admin_invalid_row() {
    assert!(matches!(
        decode_admin_rows(&json_data(json!({"teams": []}))),
        Err(UserInfoStoreError::AdminRowsMissing)
    ));
    assert!(matches!(
        decode_admin_rows(&json_data(json!([]))),
        Err(UserInfoStoreError::AdminRowNotObject)
    ));
    assert!(matches!(
        decode_admin_rows(&json_data(json!([{"teams": 5, "keys": []}]))),
        Err(UserInfoStoreError::AdminFieldNotList("teams"))
    ));
    assert!(matches!(
        decode_admin_rows(&json_data(json!([{"teams": [1], "keys": []}]))),
        Err(UserInfoStoreError::AdminTeamNotObject)
    ));
    assert!(matches!(
        decode_admin_rows(&json_data(json!([{"teams": [], "keys": [1]}]))),
        Err(UserInfoStoreError::AdminKeyNotObject)
    ));
    let rows = decode_admin_rows(&json_data(json!([{
        "teams": null,
        "keys": [{"token": "hash-null-models", "models": null}],
    }])))
    .unwrap();
    assert!(rows.teams.is_empty());
    assert_eq!(rows.keys.len(), 1);
    assert!(rows.keys[0].models.is_empty());
}

#[tokio::test]
async fn admin_self_missing() {
    let mut store = FakeStore::new();
    store.admin = admin_rows();
    let teams = FakeTeams::listed(Vec::new());
    let caller = auth(Some("admin"), Some("proxy_admin"));
    let request = request(None, &caller);
    let hours = Hours;
    let response = v1::user_info(
        Some(&store),
        &teams,
        None::<&RecordingCache>,
        runtime(&hours),
        &request,
    )
    .await
    .unwrap();
    assert!(response.user_info.is_none());
    assert_eq!(response.keys.len(), 2);
    assert_eq!(response.teams.len(), 2);
    assert_eq!(
        store.recorded(),
        vec![String::from("admin"), String::from("user:admin")]
    );
}

#[tokio::test]
async fn admin_metadata_asymmetry() {
    let mut store = FakeStore::new();
    store.users.push(user(json!({
        "user_id": "admin",
        "metadata": {"scim_roles": ["r"], "team": "core"},
    })));
    let teams = FakeTeams::listed(Vec::new());
    let admin_caller = auth(Some("admin"), Some("proxy_admin"));
    let admin_request = request(None, &admin_caller);
    let hours = Hours;
    let admin_response = v1::user_info(
        Some(&store),
        &teams,
        None::<&RecordingCache>,
        runtime(&hours),
        &admin_request,
    )
    .await
    .unwrap();
    let admin_payload = admin_response.user_info.unwrap();
    let admin_metadata = admin_payload.0.get("metadata").unwrap();
    assert!(
        serde_json::to_value(admin_metadata)
            .unwrap()
            .get("scim_roles")
            .is_some()
    );
    assert!(admin_payload.0.get("model_max_budget_usage").is_none());
    let self_caller = auth(Some("admin"), Some("internal_user"));
    let self_request = request(None, &self_caller);
    let self_response = v1::user_info(
        Some(&store),
        &teams,
        None::<&RecordingCache>,
        runtime(&hours),
        &self_request,
    )
    .await
    .unwrap();
    let self_payload = self_response.user_info.unwrap();
    let self_metadata = self_payload.0.get("metadata").unwrap();
    assert!(
        serde_json::to_value(self_metadata)
            .unwrap()
            .get("scim_roles")
            .is_none()
    );
    assert!(self_payload.0.get("model_max_budget_usage").is_some());
}

#[test]
fn native_admin_results_redacted() {
    let rows = AdminRows {
        teams: vec![team(json!({"team_id": "t1"}))],
        keys: vec![key(json!({"token": "hash-super-secret"}))],
    };
    let summary = redacted_results_summary(&rows);
    assert_eq!(summary, "keys=1, teams=1");
    assert!(!summary.contains("hash-super-secret"));
}
