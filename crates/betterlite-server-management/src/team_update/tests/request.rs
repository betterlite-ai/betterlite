use betterlite_db::budget_permission_rows::JsonData;
use betterlite_server_base::team_access::access::TeamRole;

use super::support::{FakeFlag, Scenario, json};
use crate::team_request_contracts::update::UpdateTeamRequest;
use crate::team_update::steps::DB_NOT_CONNECTED_ERROR;

async fn status_text(scenario: &Scenario, text: &str) -> (u16, String) {
    let error = scenario
        .run(text)
        .call()
        .await
        .expect_err("the update fails");
    (error.status_code(), error.message().to_owned())
}

#[tokio::test]
async fn team_update() {
    let scenario = Scenario::new();
    let response = scenario
        .run(r#"{"team_id":"team-1","team_alias":"Renamed"}"#)
        .call()
        .await
        .expect("the update lands");
    assert_eq!(response.team_id, "team-1");
    assert_eq!(
        response.data.fields.base.team_alias.as_deref(),
        Some("Team One")
    );
    let records = scenario.fake.records();
    assert_eq!(
        records.written.as_ref().and_then(|kv| kv.get("team_alias")),
        Some(&JsonData::String("Renamed".to_owned()))
    );
    assert!(records.calls.iter().any(|call| call == "write_team"));
    assert!(records.calls.iter().any(|call| call == "refresh_cache"));
}

#[tokio::test]
async fn readonly_field_denied() {
    let scenario = Scenario::team_admin(&["max_budget"]);
    let (status, message) =
        status_text(&scenario, r#"{"team_id":"team-1","team_alias":"X"}"#).await;
    assert_eq!(status, 403);
    assert!(
        message.contains("do not have permission to update 'team_alias'"),
        "{message}"
    );
    assert!(
        !scenario
            .fake
            .records()
            .calls
            .iter()
            .any(|call| call == "write_team")
    );
}

#[tokio::test]
async fn organization_change() {
    let scenario = Scenario::new();
    scenario
        .run(r#"{"team_id":"team-1","organization_id":"org-2"}"#)
        .call()
        .await
        .expect("a proxy admin moves the team");
    let records = scenario.fake.records();
    assert_eq!(records.moves, vec!["org-2".to_owned()]);
    assert!(
        !records
            .calls
            .iter()
            .any(|call| call == "destination_org_admin")
    );
    assert_eq!(records.org_limits.as_deref(), Some("org-2"));
    assert_eq!(
        records
            .written
            .as_ref()
            .and_then(|kv| kv.get("organization_id")),
        Some(&JsonData::String("org-2".to_owned()))
    );
}

#[tokio::test]
async fn partial_write_order() {
    let mut scenario = Scenario::new();
    scenario.fake.budget_id = Some("budget-new".to_owned());
    scenario.fake = scenario.fake.failing("write_team");
    let error = scenario
        .run(r#"{"team_id":"team-1","team_member_budget":10}"#)
        .call()
        .await
        .expect_err("the final write fails");
    assert_eq!(error.status_code(), 500);
    let records = scenario.fake.records();
    let upsert = records
        .calls
        .iter()
        .position(|call| call == "upsert_member_budget")
        .expect("the member budget was written first");
    let backfill = records
        .calls
        .iter()
        .position(|call| call == "backfill_member_budgets")
        .expect("the roster was backfilled");
    let write = records
        .calls
        .iter()
        .position(|call| call == "write_team")
        .expect("the team write was attempted");
    assert!(upsert < backfill && backfill < write);
    assert!(!records.calls.iter().any(|call| call == "refresh_cache"));
}

#[tokio::test]
async fn no_database() {
    let mut scenario = Scenario::new();
    scenario.fake.flags.insert(FakeFlag::NoDatabase);
    let (status, message) = status_text(&scenario, r#"{"team_id":"team-1"}"#).await;
    assert_eq!(status, 500);
    assert_eq!(message, DB_NOT_CONNECTED_ERROR);
    assert_eq!(
        scenario.fake.records().calls,
        vec!["database_connected".to_owned()]
    );
}

#[test]
fn missing_team_id() {
    let error = UpdateTeamRequest::from_value(&json(r#"{"team_alias":"X"}"#))
        .expect_err("team_id is required");
    assert!(error.to_string().contains("team_id"), "{error}");
}

#[tokio::test]
async fn negative_budget_fields() {
    let scenario = Scenario::new();
    let (status, message) = status_text(&scenario, r#"{"team_id":"team-1","max_budget":-1}"#).await;
    assert_eq!(status, 400);
    assert_eq!(
        message,
        "max_budget must be a non-negative finite number. Received: -1"
    );
    let (soft_status, soft_message) =
        status_text(&scenario, r#"{"team_id":"team-1","soft_budget":-2.5}"#).await;
    assert_eq!(soft_status, 400);
    assert_eq!(
        soft_message,
        "soft_budget must be a non-negative finite number. Received: -2.5"
    );
}

#[test]
fn nonfinite_budget_fields() {
    assert!(
        UpdateTeamRequest::from_value(&json(r#"{"team_id":"team-1","max_budget":1e9999}"#))
            .is_err(),
        "an overflowing JSON number does not decode"
    );
    assert!(
        UpdateTeamRequest::from_value(&json(
            r#"{"team_id":"team-1","team_member_budget":"Infinity"}"#
        ))
        .is_err(),
        "a non-finite string amount does not decode"
    );
}

#[tokio::test]
async fn missing_team_admin_404() {
    let mut scenario = Scenario::new();
    scenario.fake = scenario.fake.without_team();
    let (status, message) = status_text(&scenario, r#"{"team_id":"team-1"}"#).await;
    assert_eq!(status, 404);
    assert_eq!(message, "Team not found, passed team_id=team-1");
}

#[tokio::test]
async fn missing_team_other_403() {
    let mut scenario = Scenario::member("alice");
    scenario.fake = scenario.fake.without_team();
    let (status, message) = status_text(&scenario, r#"{"team_id":"team-1"}"#).await;
    assert_eq!(status, 403);
    assert_eq!(message, "You do not have access to this team");
}

#[tokio::test]
async fn unrelated_team_403() {
    let mut scenario = Scenario::member("alice");
    scenario.fake.role = None;
    let (status, message) = status_text(&scenario, r#"{"team_id":"team-1"}"#).await;
    assert_eq!(status, 403);
    assert_eq!(message, "You do not have access to this team");
    assert!(
        !scenario
            .fake
            .records()
            .calls
            .iter()
            .any(|call| call == "write_team")
    );
}

#[tokio::test]
async fn team_admin_filtered_request() {
    let scenario = Scenario::team_admin(&["max_budget"]);
    scenario
        .run(r#"{"team_id":"team-1","team_alias":"Team One","max_budget":90}"#)
        .call()
        .await
        .expect("a permitted budget change passes");
    let records = scenario.fake.records();
    let written = records
        .written
        .expect("the team write carries the filtered request");
    assert_eq!(
        written.get("max_budget"),
        Some(&JsonData::Number(
            serde_json::Number::from_f64(90.0).expect("a finite number")
        ))
    );
    assert!(
        !written.contains_key("team_alias"),
        "the unchanged resend is dropped"
    );
}

#[tokio::test]
async fn invalid_duration() {
    let scenario = Scenario::new();
    let (status, message) =
        status_text(&scenario, r#"{"team_id":"team-1","budget_duration":"5z"}"#).await;
    assert_eq!(status, 400);
    assert_eq!(
        message,
        "invalid budget_duration: use a format like '1h', '24h', '7d', or '30d'"
    );
}

#[tokio::test]
async fn invalid_model_budget() {
    let scenario = Scenario::new();
    let (status, message) = status_text(
        &scenario,
        r#"{"team_id":"team-1","model_max_budget":{"gpt-4":{"max_budget":-1,"budget_duration":"1d"}}}"#,
    )
    .await;
    assert_eq!(status, 400);
    assert_eq!(
        message,
        "model_max_budget['gpt-4'].max_budget must be a non-negative finite number. Received: -1"
    );
}

#[tokio::test]
async fn destination_admin_moves_team() {
    let mut scenario = Scenario::member("alice");
    scenario.fake.role = Some(TeamRole::OrgAdmin);
    scenario.fake.flags.insert(FakeFlag::DestinationAdmin);
    scenario
        .run(r#"{"team_id":"team-1","organization_id":"org-2"}"#)
        .call()
        .await
        .expect("the destination org admin moves the team");
    let records = scenario.fake.records();
    assert!(
        records
            .calls
            .iter()
            .any(|call| call == "destination_org_admin")
    );
    assert_eq!(records.moves, vec!["org-2".to_owned()]);
}

#[tokio::test]
async fn invalid_router_weights() {
    let error = UpdateTeamRequest::from_value(&json(
        r#"{"team_id":"team-1","router_settings":{"weights":{"gpt-4":{"dep-1":0}}}}"#,
    ))
    .expect_err("weights without a positive entry are rejected");
    assert_eq!(
        error.to_string(),
        "Each nonempty weights group must contain at least one positive weight"
    );
    let scenario = Scenario::new();
    scenario
        .run(r#"{"team_id":"team-1","router_settings":{"weights":{"gpt-4":{"dep-1":1}}}}"#)
        .call()
        .await
        .expect("valid weights reach the database guard");
    assert!(
        scenario
            .fake
            .records()
            .calls
            .iter()
            .any(|call| call == "validate_router_weights")
    );
}
