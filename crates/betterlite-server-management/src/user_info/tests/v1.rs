use std::collections::BTreeMap;

use betterlite_auth::model_budget_values::budget_config::BudgetRuntime;
use betterlite_auth::model_budget_values::usage_report::ModelBudgetUsage;
use chrono::Utc;
use rust_decimal::Decimal;

use crate::user_contracts::decode_user_info_query;
use crate::user_info::error::DATABASE_NOT_CONNECTED_V1;
use crate::user_info::keys::KeyOptions;
use crate::user_info::metadata::redact_scim_metadata;
use crate::user_info::teams::{MergedTeams, TeamEntry, merge_teams};
use crate::user_info::{enforce_user_info_access, v1};

use super::support::{
    FakeStore, FakeTeams, Hours, RecordingCache, auth, json, key, listed_team, request, team, user,
};

fn runtime(hours: &Hours) -> BudgetRuntime<'_> {
    BudgetRuntime {
        durations: hours,
        now: Utc::now(),
    }
}

fn options() -> KeyOptions<'static> {
    KeyOptions {
        master_key_hash: None,
        disable_master_key_return: false,
    }
}

#[tokio::test]
async fn v1_self_default() {
    let mut store = FakeStore::new();
    store
        .users
        .push(user(json!({"user_id": "u1", "spend": 1.5})));
    store.keys.push(key(
        json!({"token": "hash-1", "user_id": "u1", "spend": 0.5}),
    ));
    let teams = FakeTeams::listed(Vec::new());
    let caller = auth(Some("u1"), Some("internal_user"));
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
    assert_eq!(response.user_id.as_deref(), Some("u1"));
    assert!(response.user_info.is_some());
    let body = serde_json::to_value(&response).expect("the v1 response serializes");
    let info = body["user_info"]
        .as_object()
        .expect("the v1 user_info is an object");
    // the five Prisma-only relations are not fields of the declared model, so they never reach the body
    assert!(
        [
            "litellm_organization_table",
            "invitations_created",
            "invitations_updated",
            "invitations_user",
            "verified_subjects",
        ]
        .iter()
        .all(|relation| !info.contains_key(*relation))
    );
    assert_eq!(response.keys.len(), 1);
    assert_eq!(response.keys[0]["team_alias"], json!("None"));
    assert_eq!(teams.requested(), vec![Some(String::from("u1"))]);
    assert_eq!(
        store.recorded(),
        vec![String::from("user:u1"), String::from("keys:u1")]
    );
}

#[tokio::test]
async fn v1_admin_explicit_target() {
    let mut store = FakeStore::new();
    store.users.push(user(json!({"user_id": "u2"})));
    let teams = FakeTeams::listed(Vec::new());
    let caller = auth(Some("admin"), Some("proxy_admin"));
    let request = request(Some("u2"), &caller);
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
    assert_eq!(response.user_id.as_deref(), Some("u2"));
    assert!(!store.recorded().contains(&String::from("admin")));
}

#[tokio::test]
async fn v1_other_forbidden() {
    let store = FakeStore::new();
    let teams = FakeTeams::listed(Vec::new());
    let caller = auth(Some("u1"), Some("internal_user"));
    let request = request(Some("u2"), &caller);
    let hours = Hours;
    let error = v1::user_info(
        Some(&store),
        &teams,
        None::<&RecordingCache>,
        runtime(&hours),
        &request,
    )
    .await
    .unwrap_err();
    assert_eq!(
        error.to_string(),
        "key not allowed to access this user's info. user_id=u2, key's user_id=u1"
    );
    assert_eq!(error.http_status(), Some(403));
    assert!(store.recorded().is_empty());
    assert!(teams.requested().is_empty());
}

#[test]
fn plus_space_recheck() {
    let decoded = decode_user_info_query("user_id=u+1", Some("u 1"));
    assert_eq!(decoded.as_deref(), Some("u+1"));
    let space_caller = auth(Some("u 1"), Some("internal_user"));
    let space_request = request(decoded.as_deref(), &space_caller);
    let error =
        enforce_user_info_access(space_request.user_id.as_deref(), &space_request).unwrap_err();
    assert_eq!(
        error.to_string(),
        "key not allowed to access this user's info. user_id=u+1, key's user_id=u 1"
    );
    let plus_caller = auth(Some("u+1"), Some("internal_user"));
    let plus_request = request(decoded.as_deref(), &plus_caller);
    enforce_user_info_access(plus_request.user_id.as_deref(), &plus_request).unwrap();
}

#[tokio::test]
async fn v1_unbound_missing() {
    let store = FakeStore::new();
    let teams = FakeTeams::listed(Vec::new());
    let caller = auth(None, Some("internal_user"));
    let request = request(None, &caller);
    let hours = Hours;
    let error = v1::user_info(
        Some(&store),
        &teams,
        None::<&RecordingCache>,
        runtime(&hours),
        &request,
    )
    .await
    .unwrap_err();
    assert_eq!(error.to_string(), "User None not found");
    assert_eq!(error.http_status(), Some(404));
}

#[tokio::test]
async fn v1_missing_user() {
    let store = FakeStore::new();
    let teams = FakeTeams::listed(Vec::new());
    let caller = auth(Some("u1"), Some("internal_user"));
    let request = request(None, &caller);
    let hours = Hours;
    let error = v1::user_info(
        Some(&store),
        &teams,
        None::<&RecordingCache>,
        runtime(&hours),
        &request,
    )
    .await
    .unwrap_err();
    assert_eq!(error.to_string(), "User u1 not found");
}

#[tokio::test]
async fn v1_database_absent() {
    let teams = FakeTeams::listed(Vec::new());
    let caller = auth(Some("u1"), Some("internal_user"));
    let request = request(None, &caller);
    let hours = Hours;
    let error = v1::user_info(
        None::<&FakeStore>,
        &teams,
        None::<&RecordingCache>,
        runtime(&hours),
        &request,
    )
    .await
    .unwrap_err();
    assert_eq!(error.to_string(), DATABASE_NOT_CONNECTED_V1);
    assert_eq!(error.http_status(), None);
}

#[tokio::test]
async fn team_merge_order_and_dedup() {
    let mut store = FakeStore::new();
    store
        .teams
        .push(team(json!({"team_id": "t2", "team_alias": "beta"})));
    store
        .teams
        .push(team(json!({"team_id": "t3", "team_alias": "gamma"})));
    let service = FakeTeams::listed(vec![
        listed_team(json!({"team_id": "t2", "team_alias": "beta"})),
        listed_team(json!({"team_id": "t1", "team_alias": "alpha"})),
    ]);
    let merged = merge_teams(
        &service,
        &store,
        Some("u1"),
        &[String::from("t2"), String::from("t3")],
        Some("u1"),
    )
    .await
    .unwrap();
    assert_eq!(merged.alias_teams.as_ref().unwrap().len(), 3);
    let mut entries = merged.entries;
    assert_eq!(entries.len(), 3);
    entries.sort_by(|left, right| left.team_alias().cmp(right.team_alias()));
    let ids: Vec<&str> = entries.iter().map(TeamEntry::team_id).collect();
    assert_eq!(ids, vec!["t1", "t2", "t3"]);
    let listed = entries[0].to_json().unwrap();
    assert!(listed.get("team_memberships").is_some());
    let appended = entries[2].to_json().unwrap();
    assert!(appended.get("team_memberships").is_none());
}

#[tokio::test]
async fn team_service_failure() {
    let mut store = FakeStore::new();
    store.users.push(user(json!({"user_id": "u1"})));
    let service = FakeTeams::failed();
    let caller = auth(Some("u1"), Some("internal_user"));
    let request = request(None, &caller);
    let hours = Hours;
    let error = v1::user_info(
        Some(&store),
        &service,
        None::<&RecordingCache>,
        runtime(&hours),
        &request,
    )
    .await
    .unwrap_err();
    assert_eq!(error.to_string(), "the team service failed");
    assert_eq!(error.http_status(), None);
}

#[tokio::test]
async fn caller_team_fallback() {
    let mut store = FakeStore::new();
    store
        .users
        .push(user(json!({"user_id": "u1", "teams": ["t1"]})));
    store
        .teams
        .push(team(json!({"team_id": "t1", "team_alias": "one"})));
    let service = FakeTeams::not_a_list();
    let merged = merge_teams(&service, &store, None, &[], Some("u1"))
        .await
        .unwrap();
    assert_eq!(service.requested(), vec![None]);
    assert!(merged.alias_teams.is_none());
    assert_eq!(merged.entries.len(), 1);
    assert_eq!(merged.entries[0].team_id(), "t1");
}

#[tokio::test]
async fn nonlist_team_result() {
    let mut store = FakeStore::new();
    store
        .teams
        .push(team(json!({"team_id": "t1", "team_alias": "unlisted"})));
    let service = FakeTeams::not_a_list();
    let merged = merge_teams(
        &service,
        &store,
        Some("u1"),
        &[String::from("t1")],
        Some("u1"),
    )
    .await
    .unwrap();
    assert!(merged.alias_teams.is_none());
    assert_eq!(merged.entries.len(), 1);
    let record = user(json!({"user_id": "u1", "teams": ["t1"]}));
    let keys = vec![key(
        json!({"token": "hash-1", "user_id": "u1", "team_id": "t1"}),
    )];
    let response = v1::build_user_info_response(
        Some(&record),
        Some(&keys),
        merged,
        &BTreeMap::new(),
        &options(),
    )
    .unwrap();
    assert_eq!(response.keys[0]["team_alias"], json!(null));
}

#[tokio::test]
async fn alias_uses_merged_teams() {
    let mut store = FakeStore::new();
    store
        .teams
        .push(team(json!({"team_id": "t2", "team_alias": "appended"})));
    let service = FakeTeams::listed(vec![listed_team(
        json!({"team_id": "t1", "team_alias": "listed"}),
    )]);
    let merged = merge_teams(
        &service,
        &store,
        Some("u1"),
        &[String::from("t2")],
        Some("u1"),
    )
    .await
    .unwrap();
    let record = user(json!({"user_id": "u1", "teams": ["t2"]}));
    let keys = vec![
        key(json!({"token": "hash-1", "user_id": "u1", "team_id": "t1"})),
        key(json!({"token": "hash-2", "user_id": "u1", "team_id": "t2"})),
    ];
    let response = v1::build_user_info_response(
        Some(&record),
        Some(&keys),
        merged,
        &BTreeMap::new(),
        &options(),
    )
    .unwrap();
    assert_eq!(response.keys[0]["team_alias"], json!("listed"));
    assert_eq!(response.keys[1]["team_alias"], json!("appended"));
}

#[test]
fn response_nulls_and_spend() {
    let keys = vec![
        key(json!({"token": "hash-1", "user_id": "u1", "spend": 1.25})),
        key(json!({"token": "hash-2", "user_id": "u1", "spend": 0.75})),
    ];
    let usage = BTreeMap::from([(
        String::from("gpt-4"),
        ModelBudgetUsage {
            current_spend: Decimal::TWO,
            budget_limit: Some(Decimal::from(5_i64)),
            time_period: String::from("1h"),
        },
    )]);
    let response = v1::build_user_info_response(
        None,
        Some(&keys),
        MergedTeams {
            entries: Vec::new(),
            alias_teams: None,
        },
        &usage,
        &options(),
    )
    .unwrap();
    let info = response.user_info.expect("the synthesized spend payload");
    let value = serde_json::to_value(&info).unwrap();
    assert_eq!(value["spend"].as_f64(), Some(2.0_f64));
    assert_eq!(value["metadata"], json!(null));
    let report = &value["model_max_budget_usage"]["gpt-4"];
    assert_eq!(report["current_spend"].as_f64(), Some(2.0_f64));
    assert_eq!(report["budget_limit"].as_f64(), Some(5.0_f64));
    assert_eq!(report["time_period"], json!("1h"));
    assert_eq!(response.user_id, None);
    assert!(response.teams.is_empty());
}

#[test]
fn password_removed() {
    let record = user(json!({"user_id": "u1", "password": "s3cret"}));
    let response = v1::build_user_info_response(
        Some(&record),
        Some(&[]),
        MergedTeams {
            entries: Vec::new(),
            alias_teams: None,
        },
        &BTreeMap::new(),
        &options(),
    )
    .unwrap();
    let payload = response.user_info.unwrap();
    assert!(!payload.0.contains_key("password"));
    assert!(!serde_json::to_string(&payload).unwrap().contains("s3cret"));
}

#[test]
fn directory_metadata_redacted() {
    let record = user(json!({
        "user_id": "u1",
        "metadata": {"scim_enterprise": "x", "scim_roles": ["r"], "team": "core", "other": 1}
    }));
    let response = v1::build_user_info_response(
        Some(&record),
        Some(&[]),
        MergedTeams {
            entries: Vec::new(),
            alias_teams: None,
        },
        &BTreeMap::new(),
        &options(),
    )
    .unwrap();
    let payload = response.user_info.unwrap();
    let metadata = &payload.0["metadata"];
    assert_eq!(
        serde_json::to_value(metadata).unwrap(),
        json!({"team": "core", "other": 1})
    );
}

#[test]
fn metadata_other_values_preserved() {
    let record = user(json!({
        "user_id": "u1",
        "metadata": {"scim_entitlements": "x", "keep": {"nested": true}, "rows": [1, 2]}
    }));
    let response = v1::build_user_info_response(
        Some(&record),
        Some(&[]),
        MergedTeams {
            entries: Vec::new(),
            alias_teams: None,
        },
        &BTreeMap::new(),
        &options(),
    )
    .unwrap();
    let payload = response.user_info.unwrap();
    let metadata = &payload.0["metadata"];
    assert_eq!(
        serde_json::to_value(metadata).unwrap(),
        json!({"keep": {"nested": true}, "rows": [1, 2]})
    );
    let plain = user(json!({"user_id": "u1", "metadata": {"team": "core"}}));
    assert!(redact_scim_metadata(plain.metadata.as_ref()).is_some());
}

#[tokio::test]
async fn model_budget_usage() {
    let mut store = FakeStore::new();
    store.users.push(user(json!({
        "user_id": "u1",
        "model_max_budget": {"gpt-4": {"budget_duration": "1h", "max_budget": 5}}
    })));
    let teams = FakeTeams::listed(Vec::new());
    let cache = RecordingCache::new(Decimal::TWO);
    let caller = auth(Some("u1"), Some("internal_user"));
    let request = request(None, &caller);
    let hours = Hours;
    let response = v1::user_info(
        Some(&store),
        &teams,
        Some(&cache),
        runtime(&hours),
        &request,
    )
    .await
    .unwrap();
    assert_eq!(
        cache.recorded(),
        vec![String::from("user_model_spend:u1:gpt-4:1h")]
    );
    let payload = response.user_info.unwrap();
    let value = serde_json::to_value(&payload).unwrap();
    let usage = &value["model_max_budget_usage"]["gpt-4"];
    assert_eq!(usage["time_period"], json!("1h"));
    assert_eq!(usage["current_spend"].as_f64(), Some(2.0_f64));
    assert_eq!(usage["budget_limit"].as_f64(), Some(5.0_f64));
}
