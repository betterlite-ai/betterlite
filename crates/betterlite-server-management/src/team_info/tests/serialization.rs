use std::collections::BTreeMap;

use betterlite_db::budget_permission_rows::JsonData;

use super::ADMIN;
use super::SIMPLE_TEAM;
use super::support::{
    Call, FakeStore, OrgRolesFake, access, auth, budget, data, membership, run, settings,
};

// a membership whose budget stores every datetime column zone-less, as the TIMESTAMP columns do
const FULL_MEMBERSHIP: &str = r#"{"user_id":"u1","team_id":"t1","litellm_budget_table":{"budget_id":"b1","max_budget":10,"created_at":"2024-01-01T00:00:00","budget_reset_at":"2024-02-01T00:00:00","temp_budget_expiry":"2030-01-01T00:00:00"}}"#;

#[tokio::test]
async fn membership_budget_timestamps_use_pydantic_utc_text() {
    let caller = auth(ADMIN);
    let roles = OrgRolesFake::new(&[]);
    let team_access = access(&roles);
    let general_settings = settings(None);
    let call = Call {
        auth: &caller,
        access: &team_access,
        settings: &general_settings,
    };
    let mut store = FakeStore::new(Some(data(SIMPLE_TEAM)));
    store.memberships = vec![membership(FULL_MEMBERSHIP)];
    let response = run(Some(&store), Some("t1"), None, call)
        .await
        .expect("the membership reads");
    let serialized = serde_json::to_string(&response).expect("the response serializes");
    let JsonData::Object(fields) = data(&serialized) else {
        panic!("the response is an object");
    };
    let Some(JsonData::Array(memberships)) = fields.get("team_memberships") else {
        panic!("the response carries team_memberships");
    };
    let Some(JsonData::Object(member)) = memberships.first() else {
        panic!("the membership is an object");
    };
    let Some(JsonData::Object(table)) = member.get("litellm_budget_table") else {
        panic!("the membership carries its budget");
    };
    assert_eq!(
        table.get("temp_budget_expiry"),
        Some(&JsonData::String(String::from("2030-01-01T00:00:00Z")))
    );
    assert_eq!(
        table.get("created_at"),
        Some(&JsonData::String(String::from("2024-01-01T00:00:00Z")))
    );
    assert_eq!(
        table.get("budget_reset_at"),
        Some(&JsonData::String(String::from("2024-02-01T00:00:00Z")))
    );
}

#[tokio::test]
async fn base_membership_budget_keeps_no_created_at() {
    let caller = auth(ADMIN);
    let roles = OrgRolesFake::new(&[]);
    let team_access = access(&roles);
    let general_settings = settings(None);
    let call = Call {
        auth: &caller,
        access: &team_access,
        settings: &general_settings,
    };
    let mut store = FakeStore::new(Some(data(SIMPLE_TEAM)));
    store.memberships = vec![membership(
        r#"{"user_id":"u1","team_id":"t1","litellm_budget_table":{"budget_id":"b1","temp_budget_expiry":"2030-01-01T00:00:00"}}"#,
    )];
    let response = run(Some(&store), Some("t1"), None, call)
        .await
        .expect("the membership reads");
    let JsonData::Object(fields) =
        data(&serde_json::to_string(&response).expect("the response serializes"))
    else {
        panic!("the response is an object");
    };
    let Some(JsonData::Array(memberships)) = fields.get("team_memberships") else {
        panic!("the response carries team_memberships");
    };
    let Some(JsonData::Object(member)) = memberships.first() else {
        panic!("the membership is an object");
    };
    let Some(JsonData::Object(table)) = member.get("litellm_budget_table") else {
        panic!("the membership carries its budget");
    };
    assert_eq!(
        table.get("temp_budget_expiry"),
        Some(&JsonData::String(String::from("2030-01-01T00:00:00Z")))
    );
    assert_eq!(table.get("created_at"), None);
}

#[tokio::test]
async fn membership_without_budget_serializes_null() {
    let caller = auth(ADMIN);
    let roles = OrgRolesFake::new(&[]);
    let team_access = access(&roles);
    let general_settings = settings(None);
    let call = Call {
        auth: &caller,
        access: &team_access,
        settings: &general_settings,
    };
    let mut store = FakeStore::new(Some(data(SIMPLE_TEAM)));
    store.memberships = vec![membership(r#"{"user_id":"u1","team_id":"t1"}"#)];
    let response = run(Some(&store), Some("t1"), None, call)
        .await
        .expect("the membership reads");
    let JsonData::Object(fields) =
        data(&serde_json::to_string(&response).expect("the response serializes"))
    else {
        panic!("the response is an object");
    };
    let Some(JsonData::Array(memberships)) = fields.get("team_memberships") else {
        panic!("the response carries team_memberships");
    };
    let Some(JsonData::Object(member)) = memberships.first() else {
        panic!("the membership is an object");
    };
    assert_eq!(member.get("litellm_budget_table"), Some(&JsonData::Null));
}

#[tokio::test]
async fn team_member_budget_timestamps_use_pydantic_utc_text() {
    let caller = auth(ADMIN);
    let roles = OrgRolesFake::new(&[]);
    let team_access = access(&roles);
    let general_settings = settings(None);
    let call = Call {
        auth: &caller,
        access: &team_access,
        settings: &general_settings,
    };
    let mut store = FakeStore::new(Some(data(
        r#"{"team_id":"t1","metadata":{"team_member_budget_id":"b1"}}"#,
    )));
    store.budgets = BTreeMap::from([(
        String::from("b1"),
        budget(
            r#"{"budget_id":"b1","created_at":"2024-01-01T00:00:00","temp_budget_expiry":"2030-01-01T00:00:00"}"#,
        ),
    )]);
    let response = run(Some(&store), Some("t1"), None, call)
        .await
        .expect("the team reads with its default budget");
    let JsonData::Object(fields) =
        data(&serde_json::to_string(&response).expect("the response serializes"))
    else {
        panic!("the response is an object");
    };
    let Some(JsonData::Object(info)) = fields.get("team_info") else {
        panic!("the response carries team_info");
    };
    let Some(JsonData::Object(table)) = info.get("team_member_budget_table") else {
        panic!("the team carries its default budget");
    };
    assert_eq!(
        table.get("created_at"),
        Some(&JsonData::String(String::from("2024-01-01T00:00:00Z")))
    );
    assert_eq!(
        table.get("temp_budget_expiry"),
        Some(&JsonData::String(String::from("2030-01-01T00:00:00Z")))
    );
}
