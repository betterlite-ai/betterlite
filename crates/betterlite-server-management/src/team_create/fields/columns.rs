use std::collections::BTreeMap;

use betterlite_db::budget_permission_rows::JsonData;
use serde_json::Number;

// the NewTeamRequest members LiteLLM_TeamTable declares as columns, in the model's declaration order
const TEAM_COLUMNS: [&str; 25] = [
    "team_alias",
    "team_id",
    "organization_id",
    "admins",
    "members",
    "team_member_permissions",
    "metadata",
    "tpm_limit",
    "rpm_limit",
    "tpd_limit",
    "max_budget",
    "soft_budget",
    "budget_duration",
    "budget_limits",
    "models",
    "blocked",
    "router_settings",
    "access_group_ids",
    "default_team_member_models",
    "policies",
    "model_max_budget",
    "model_spend",
    "allow_team_guardrail_config",
    "object_permission",
    "members_with_roles",
];

// the declared columns the dumped request holds, keeping an explicit null out of the row
pub(super) fn copy_columns(
    fields: &mut BTreeMap<String, JsonData>,
    declared: &BTreeMap<String, JsonData>,
) {
    for name in TEAM_COLUMNS {
        if let Some(value) = declared.get(name) {
            if !matches!(value, JsonData::Null) {
                fields.insert(name.to_owned(), value.clone());
            }
        }
    }
}

// the TeamBase and LiteLLM_TeamTable defaults model_dump keeps, since they are never None
pub(super) fn insert_defaults(fields: &mut BTreeMap<String, JsonData>) {
    for name in ["admins", "members", "models"] {
        if !fields.contains_key(name) {
            fields.insert(name.to_owned(), JsonData::Array(Vec::new()));
        }
    }
    if !fields.contains_key("blocked") {
        fields.insert("blocked".to_owned(), JsonData::Bool(false));
    }
    if !fields.contains_key("model_spend") {
        fields.insert("model_spend".to_owned(), JsonData::Object(BTreeMap::new()));
    }
    if !matches!(fields.get("model_max_budget"), Some(JsonData::Object(_))) {
        fields.insert(
            "model_max_budget".to_owned(),
            JsonData::Object(BTreeMap::new()),
        );
    }
    fields.insert(
        "allow_team_guardrail_config".to_owned(),
        JsonData::Bool(false),
    );
    fields.insert("members_with_roles".to_owned(), JsonData::Array(Vec::new()));
}

pub(super) fn insert_model_id(fields: &mut BTreeMap<String, JsonData>, model_id: Option<i64>) {
    if let Some(model_id) = model_id {
        fields.insert(
            "model_id".to_owned(),
            JsonData::Number(Number::from(model_id)),
        );
    }
}
