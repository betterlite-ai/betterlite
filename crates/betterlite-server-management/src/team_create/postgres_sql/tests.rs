#![cfg(test)]

use std::collections::BTreeMap;

use betterlite_db::budget_permission_rows::JsonData;
use rstest::rstest;

use super::insert_statement;

// A missing column arm would refuse a real team row, so each name must name its column and slot.
#[rstest]
#[case::team_id("team_id")]
#[case::team_alias("team_alias")]
#[case::organization_id("organization_id")]
#[case::object_permission_id("object_permission_id")]
#[case::admins("admins")]
#[case::members("members")]
#[case::members_with_roles("members_with_roles")]
#[case::metadata("metadata")]
#[case::max_budget("max_budget")]
#[case::soft_budget("soft_budget")]
#[case::spend("spend")]
#[case::models("models")]
#[case::max_parallel_requests("max_parallel_requests")]
#[case::tpm_limit("tpm_limit")]
#[case::rpm_limit("rpm_limit")]
#[case::tpd_limit("tpd_limit")]
#[case::budget_duration("budget_duration")]
#[case::budget_reset_at("budget_reset_at")]
#[case::blocked("blocked")]
#[case::created_at("created_at")]
#[case::updated_at("updated_at")]
#[case::model_spend("model_spend")]
#[case::model_max_budget("model_max_budget")]
#[case::router_settings("router_settings")]
#[case::team_member_permissions("team_member_permissions")]
#[case::access_group_ids("access_group_ids")]
#[case::policies("policies")]
#[case::default_team_member_models("default_team_member_models")]
#[case::budget_limits("budget_limits")]
#[case::model_id("model_id")]
#[case::allow_team_guardrail_config("allow_team_guardrail_config")]
fn every_team_column_has_a_sql_mapping(#[case] name: &str) {
    let fields = BTreeMap::from([(name.to_owned(), JsonData::Null)]);
    let (statement, parameters) = insert_statement(&fields).unwrap();
    assert!(
        statement.starts_with("INSERT INTO \"LiteLLM_TeamTable\""),
        "{name}: {statement}"
    );
    assert_eq!(parameters.len(), 1, "{name}: {statement}");
    assert!(
        statement.contains(&format!("\"{name}\"")),
        "{name}: {statement}"
    );
}

#[test]
fn unknown_columns_are_refused() {
    let fields = BTreeMap::from([(String::from("spend_history"), JsonData::Null)]);
    let error = match insert_statement(&fields) {
        Ok(_) => panic!("an unknown column is refused"),
        Err(error) => error,
    };
    assert!(error.to_string().contains("spend_history"), "{error}");
}
