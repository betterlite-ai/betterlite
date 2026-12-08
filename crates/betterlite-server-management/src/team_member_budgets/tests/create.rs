use std::collections::BTreeMap;

use betterlite_db::budget_permission_rows::JsonData;

use super::fixtures::fakes::WriteCall;
use super::fixtures::harness::fixture;
use super::fixtures::rows::{limits, metadata};
use super::{amount, supplied};
use crate::team_member_budgets::create::create_team_member_budget_table;
use crate::team_member_budgets::input::NewTeamMemberBudget;

fn data() -> BTreeMap<String, JsonData> {
    BTreeMap::from([
        (
            "metadata".to_owned(),
            JsonData::Object(metadata(&[
                ("team_member_budget_id", "caller-id"),
                ("owner", "me"),
            ])),
        ),
        (
            "team_member_budget".to_owned(),
            JsonData::String("9".to_owned()),
        ),
        (
            "team_member_budget_duration".to_owned(),
            JsonData::String("2d".to_owned()),
        ),
        (
            "team_member_rpm_limit".to_owned(),
            JsonData::String("2".to_owned()),
        ),
        (
            "team_member_tpm_limit".to_owned(),
            JsonData::String("3".to_owned()),
        ),
    ])
}

fn assert_metadata_created(data: &BTreeMap<String, JsonData>) {
    let Some(JsonData::Object(entries)) = data.get("metadata") else {
        panic!("metadata stays an object");
    };
    assert_eq!(
        entries.get("team_member_budget_id"),
        Some(&JsonData::String("created-budget".to_owned()))
    );
    assert_eq!(
        entries.get("owner"),
        Some(&JsonData::String("me".to_owned()))
    );
}

fn assert_inputs_removed(data: &BTreeMap<String, JsonData>) {
    let inputs = [
        "team_member_budget",
        "team_member_budget_duration",
        "team_member_rpm_limit",
        "team_member_tpm_limit",
    ];
    assert!(
        inputs.iter().all(|field| !data.contains_key(*field)),
        "every input field is removed from the team row"
    );
}

#[tokio::test]
async fn default_budget_create() {
    let fixture = fixture();
    let mut data = data();
    let declared = supplied(&[]);
    create_team_member_budget_table(
        &fixture.writes,
        &fixture.hex,
        &mut data,
        NewTeamMemberBudget {
            team_alias: Some("My Team"),
            team_budget_duration: Some("30d"),
            limits: limits(Some(amount(10)), Some(2), Some(3), None),
            supplied: &declared,
        },
    )
    .await
    .unwrap();

    let calls = fixture.writes.calls();
    assert_eq!(calls.len(), 1);
    let WriteCall::Created(request) = &calls[0] else {
        panic!("the create path calls new_budget");
    };
    assert_eq!(request.budget_id, "team-My-Team-budget-abc123");
    assert_eq!(request.max_budget, Some(amount(10)));
    assert_eq!(request.rpm_limit, Some(2));
    assert_eq!(request.tpm_limit, Some(3));
    assert_eq!(request.budget_duration.as_deref(), Some("30d"));
    assert_metadata_created(&data);
    assert_inputs_removed(&data);
}

#[tokio::test]
async fn member_override() {
    let fixture = fixture();
    let mut data = data();
    let declared = supplied(&["team_member_budget_duration"]);
    create_team_member_budget_table(
        &fixture.writes,
        &fixture.hex,
        &mut data,
        NewTeamMemberBudget {
            team_alias: None,
            team_budget_duration: Some("30d"),
            limits: limits(Some(amount(0)), None, Some(7), Some("1d")),
            supplied: &declared,
        },
    )
    .await
    .unwrap();

    let calls = fixture.writes.calls();
    let WriteCall::Created(request) = &calls[0] else {
        panic!("the create path calls new_budget");
    };
    assert_eq!(request.budget_id, "team-budget-abc123");
    assert_eq!(request.budget_duration.as_deref(), Some("1d"));
    assert_eq!(request.max_budget, Some(amount(0)));
    assert_eq!(request.tpm_limit, Some(7));
    assert_eq!(request.rpm_limit, None);
}
