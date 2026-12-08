#![cfg(test)]

use std::collections::BTreeMap;

use betterlite_db::budget_permission_rows::JsonData;

use super::insert_statement;

// every column insert_statement may write, in the order the enum declares them
const COLUMNS: [&str; 31] = [
    "team_id",
    "team_alias",
    "organization_id",
    "object_permission_id",
    "admins",
    "members",
    "members_with_roles",
    "metadata",
    "max_budget",
    "soft_budget",
    "spend",
    "models",
    "max_parallel_requests",
    "tpm_limit",
    "rpm_limit",
    "tpd_limit",
    "budget_duration",
    "budget_reset_at",
    "blocked",
    "created_at",
    "updated_at",
    "model_spend",
    "model_max_budget",
    "router_settings",
    "team_member_permissions",
    "access_group_ids",
    "policies",
    "default_team_member_models",
    "budget_limits",
    "model_id",
    "allow_team_guardrail_config",
];

// A missing column arm would refuse a real team row, so each name must name its column and slot.
#[test]
fn every_team_column_has_a_sql_mapping() {
    for name in COLUMNS {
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
