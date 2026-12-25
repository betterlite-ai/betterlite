use std::collections::{BTreeMap, BTreeSet};

use betterlite_db::budget_permission_rows::JsonData;
use serde_json::Number;

use super::fixtures::fakes::WriteCall;
use super::fixtures::harness::fixture;
use super::fixtures::rows::{limits, metadata};
use super::{amount, supplied};
use crate::proxy_request_contracts::budget::BudgetNewRequest;
use crate::team_member_budgets::error::TeamMemberBudgetError;
use crate::team_member_budgets::input::{ClearTeamMemberBudget, UpsertTeamMemberBudget};
use crate::team_member_budgets::upsert::{
    clear_team_member_budget_fields, upsert_team_member_budget_table,
};

fn metadata_with(id: JsonData) -> BTreeMap<String, JsonData> {
    BTreeMap::from([("team_member_budget_id".to_owned(), id)])
}

fn input_fields() -> BTreeMap<String, JsonData> {
    metadata(&[
        ("team_member_budget", "9"),
        ("team_member_budget_duration", "2d"),
        ("team_member_rpm_limit", "2"),
        ("team_member_tpm_limit", "3"),
    ])
}

fn updated_with(metadata: &BTreeMap<String, JsonData>) -> BTreeMap<String, JsonData> {
    BTreeMap::from([("metadata".to_owned(), JsonData::Object(metadata.clone()))])
}

fn input_fields_with(metadata: &BTreeMap<String, JsonData>) -> BTreeMap<String, JsonData> {
    let mut data = input_fields();
    data.insert("metadata".to_owned(), JsonData::Object(metadata.clone()));
    data
}

fn assert_metadata_id(data: &BTreeMap<String, JsonData>, expected: &str) {
    let Some(JsonData::Object(entries)) = data.get("metadata") else {
        panic!("metadata stays an object");
    };
    assert_eq!(
        entries.get("team_member_budget_id"),
        Some(&JsonData::String(expected.to_owned()))
    );
}

fn assert_input_fields_removed(data: &BTreeMap<String, JsonData>) {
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

fn assert_cap_cleared(request: &BudgetNewRequest, data: &BTreeMap<String, JsonData>) {
    assert_eq!(request.budget_id.as_deref(), Some("b1"));
    assert_eq!(
        request.supplied,
        BTreeSet::from([
            "max_budget".to_owned(),
            "budget_duration".to_owned(),
            "budget_reset_at".to_owned(),
            "rpm_limit".to_owned(),
        ])
    );
    assert_eq!(request.max_budget, None);
    assert_eq!(request.budget_duration, None);
    assert_eq!(request.budget_reset_at, None);
    assert_eq!(request.rpm_limit, None);
    assert_metadata_id(data, "b1");
    assert_input_fields_removed(data);
}

#[tokio::test]
async fn bad_default_id_creates() {
    let fixture = fixture();
    let metadata = metadata_with(JsonData::Number(Number::from(5_i64)));
    let mut updated_kv = updated_with(&metadata);
    let declared = supplied(&[]);
    upsert_team_member_budget_table(
        &fixture.writes,
        &fixture.defaults,
        &fixture.hex,
        &mut updated_kv,
        UpsertTeamMemberBudget {
            team_alias: Some("T"),
            team_budget_duration: None,
            metadata: Some(&metadata),
            limits: limits(Some(amount(7)), None, None, None),
            supplied: &declared,
        },
    )
    .await
    .unwrap();

    let calls = fixture.writes.calls();
    let WriteCall::Created(request) = &calls[0] else {
        panic!("a non-string id takes the create path");
    };
    assert_eq!(request.budget_id.as_deref(), Some("team-T-budget-abc123"));
    assert_eq!(request.max_budget, Some(amount(7)));
    assert_metadata_id(&updated_kv, "created-budget");
}

#[tokio::test]
async fn empty_id_updates() {
    let fixture = fixture();
    let metadata = metadata_with(JsonData::String(String::new()));
    let mut updated_kv = updated_with(&metadata);
    let declared = supplied(&["team_member_budget", "team_member_budget_duration"]);
    upsert_team_member_budget_table(
        &fixture.writes,
        &fixture.defaults,
        &fixture.hex,
        &mut updated_kv,
        UpsertTeamMemberBudget {
            team_alias: Some("T"),
            team_budget_duration: Some("30d"),
            metadata: Some(&metadata),
            limits: limits(None, None, None, None),
            supplied: &declared,
        },
    )
    .await
    .unwrap();

    let calls = fixture.writes.calls();
    let WriteCall::Updated(request) = &calls[0] else {
        panic!("an empty string id still updates");
    };
    assert_eq!(request.budget_id.as_deref(), Some(""));
    assert_eq!(
        request.supplied,
        BTreeSet::from([
            "max_budget".to_owned(),
            "budget_duration".to_owned(),
            "budget_reset_at".to_owned(),
        ])
    );
    assert_eq!(request.max_budget, None);
    assert_eq!(request.budget_duration, None);
    assert_eq!(request.budget_reset_at, None);
    assert_metadata_id(&updated_kv, "");
}

#[tokio::test]
async fn explicit_limit_null() {
    let fixture = fixture();
    let metadata = metadata_with(JsonData::String("b1".to_owned()));
    let mut updated_kv = updated_with(&metadata);
    let declared = supplied(&["team_member_budget"]);
    upsert_team_member_budget_table(
        &fixture.writes,
        &fixture.defaults,
        &fixture.hex,
        &mut updated_kv,
        UpsertTeamMemberBudget {
            team_alias: None,
            team_budget_duration: None,
            metadata: Some(&metadata),
            limits: limits(None, None, None, None),
            supplied: &declared,
        },
    )
    .await
    .unwrap();

    let calls = fixture.writes.calls();
    let WriteCall::Updated(request) = &calls[0] else {
        panic!("the existing id updates");
    };
    assert_eq!(request.budget_id.as_deref(), Some("b1"));
    assert_eq!(request.supplied, BTreeSet::from(["max_budget".to_owned()]));
    assert_eq!(request.max_budget, None);
    assert_eq!(request.tpm_limit, None);
    assert_eq!(request.rpm_limit, None);
}

#[tokio::test]
async fn clear_member_cap() {
    let fixture = fixture();
    let metadata = metadata_with(JsonData::String("b1".to_owned()));
    let mut updated_kv = input_fields_with(&metadata);
    let declared = supplied(&[
        "team_member_budget",
        "team_member_budget_duration",
        "team_member_rpm_limit",
    ]);
    clear_team_member_budget_fields(
        &fixture.writes,
        &fixture.defaults,
        &mut updated_kv,
        ClearTeamMemberBudget {
            metadata: Some(&metadata),
            supplied: &declared,
        },
    )
    .await
    .unwrap();

    let calls = fixture.writes.calls();
    let WriteCall::Updated(request) = &calls[0] else {
        panic!("clearing writes the budget row");
    };
    assert_cap_cleared(request, &updated_kv);
}

#[tokio::test]
async fn clear_without_default() {
    let fixture = fixture();
    let mut updated_kv = input_fields();
    let declared = supplied(&["team_member_budget"]);
    clear_team_member_budget_fields(
        &fixture.writes,
        &fixture.defaults,
        &mut updated_kv,
        ClearTeamMemberBudget {
            metadata: None,
            supplied: &declared,
        },
    )
    .await
    .unwrap();

    assert!(fixture.writes.calls().is_empty());
    assert_input_fields_removed(&updated_kv);
}

#[tokio::test]
async fn input_fields_removed() {
    let fixture = fixture();
    let mut updated_kv = input_fields();
    updated_kv.insert("metadata".to_owned(), JsonData::Null);
    let declared = supplied(&[]);
    upsert_team_member_budget_table(
        &fixture.writes,
        &fixture.defaults,
        &fixture.hex,
        &mut updated_kv,
        UpsertTeamMemberBudget {
            team_alias: None,
            team_budget_duration: None,
            metadata: None,
            limits: limits(Some(amount(4)), Some(1), None, None),
            supplied: &declared,
        },
    )
    .await
    .unwrap();

    let calls = fixture.writes.calls();
    assert!(matches!(calls[0], WriteCall::Created(_)));
    assert_input_fields_removed(&updated_kv);
    assert_metadata_id(&updated_kv, "created-budget");
}

#[tokio::test]
async fn supplied_rates_update() {
    let fixture = fixture();
    let metadata = metadata_with(JsonData::String("b2".to_owned()));
    let mut updated_kv = input_fields_with(&metadata);
    let declared = supplied(&[]);
    upsert_team_member_budget_table(
        &fixture.writes,
        &fixture.defaults,
        &fixture.hex,
        &mut updated_kv,
        UpsertTeamMemberBudget {
            team_alias: None,
            team_budget_duration: None,
            metadata: Some(&metadata),
            limits: limits(None, Some(4), Some(5), Some("1d")),
            supplied: &declared,
        },
    )
    .await
    .unwrap();

    let calls = fixture.writes.calls();
    let WriteCall::Updated(request) = &calls[0] else {
        panic!("the existing id updates");
    };
    assert_eq!(request.budget_id.as_deref(), Some("b2"));
    assert_eq!(
        request.supplied,
        BTreeSet::from([
            "budget_duration".to_owned(),
            "rpm_limit".to_owned(),
            "tpm_limit".to_owned(),
        ])
    );
    assert_eq!(request.rpm_limit, Some(4));
    assert_eq!(request.tpm_limit, Some(5));
    assert_eq!(request.budget_duration.as_deref(), Some("1d"));
    assert_input_fields_removed(&updated_kv);
}

#[tokio::test]
async fn non_object_metadata_errors() {
    let fixture = fixture();
    let metadata = metadata_with(JsonData::String("b1".to_owned()));
    let mut updated_kv = BTreeMap::from([(
        "metadata".to_owned(),
        JsonData::String("not an object".to_owned()),
    )]);
    let declared = supplied(&[]);
    let error = upsert_team_member_budget_table(
        &fixture.writes,
        &fixture.defaults,
        &fixture.hex,
        &mut updated_kv,
        UpsertTeamMemberBudget {
            team_alias: None,
            team_budget_duration: None,
            metadata: Some(&metadata),
            limits: limits(None, None, None, None),
            supplied: &declared,
        },
    )
    .await
    .unwrap_err();

    assert!(matches!(error, TeamMemberBudgetError::MetadataNotObject));
}
