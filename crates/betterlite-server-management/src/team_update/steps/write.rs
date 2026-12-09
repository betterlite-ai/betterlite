use std::collections::BTreeMap;

use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::key_user_writes::json_text::{
    FAILED_TO_SERIALIZE_JSON, JsonEncoder as _, SerdeJsonEncoder,
};
use betterlite_db::team_rows::member::Member;

use super::super::error::TeamUpdateError;
use crate::team_member_budgets::input::TEAM_MEMBER_BUDGET_ID;

const ENCODER: SerdeJsonEncoder = SerdeJsonEncoder;

#[must_use]
pub fn backfill_budget_id(updated_kv: &BTreeMap<String, JsonData>) -> Option<String> {
    let JsonData::Object(metadata) = updated_kv.get("metadata")? else {
        return None;
    };
    match metadata.get(TEAM_MEMBER_BUDGET_ID) {
        Some(JsonData::String(id)) if !id.is_empty() => Some(id.clone()),
        Some(
            JsonData::Null
            | JsonData::Bool(_)
            | JsonData::Number(_)
            | JsonData::String(_)
            | JsonData::Array(_)
            | JsonData::Object(_),
        )
        | None => None,
    }
}

// _member_user_ids: the string user ids, with duplicates and their order kept.
#[must_use]
pub fn roster_user_ids(roster: &[Member]) -> Vec<String> {
    roster
        .iter()
        .filter_map(|member| member.base.user_id.clone())
        .collect()
}

// The resolved object permission the MCP guard reads, as the list the caller sent.
#[must_use]
pub fn requested_mcp_servers(permission: &JsonData) -> Option<Vec<String>> {
    let JsonData::Object(fields) = permission else {
        return None;
    };
    let Some(JsonData::Array(items)) = fields.get("mcp_servers") else {
        return None;
    };
    Some(
        items
            .iter()
            .filter_map(|item| match item {
                JsonData::String(server) => Some(server.clone()),
                JsonData::Null
                | JsonData::Bool(_)
                | JsonData::Number(_)
                | JsonData::Array(_)
                | JsonData::Object(_) => None,
            })
            .collect(),
    )
}

// jsonify_team_object: top-level dicts, then the two list columns, become the stored JSON strings.
pub fn jsonify_team_object(updated_kv: &BTreeMap<String, JsonData>) -> BTreeMap<String, JsonData> {
    let mut converted = updated_kv.clone();
    for value in converted.values_mut() {
        if matches!(value, JsonData::Object(_)) {
            *value = JsonData::String(dump(value));
        }
    }
    for key in ["members_with_roles", "budget_limits"] {
        if let Some(value) = converted.get_mut(key)
            && matches!(value, JsonData::Array(_))
        {
            *value = JsonData::String(dump(value));
        }
    }
    converted
}

fn dump(value: &JsonData) -> String {
    ENCODER
        .encode(value)
        .unwrap_or_else(|_error| FAILED_TO_SERIALIZE_JSON.to_owned())
}

pub fn safe_dump_router_settings(value: &JsonData) -> Result<String, TeamUpdateError> {
    betterlite_logging::private_json::safe_json::safe_dumps(
        value,
        betterlite_logging::private_json::safe_json::DEFAULT_MAX_RECURSE_DEPTH,
        None,
    )
    .map_err(|error| TeamUpdateError::plain(error.to_string()))
}
