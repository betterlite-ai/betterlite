use super::error::TeamDeleteError;
use betterlite_config::sections::settings::JsonValue;
use betterlite_db::team_rows::team::LiteLLMTeamTable;
use chrono::{DateTime, Utc};
use serde::ser::Error as _;
const JSON_ENCODED_FIELDS: [&str; 5] = [
    "members_with_roles",
    "metadata",
    "model_spend",
    "model_max_budget",
    "router_settings",
];
const DISCARDED_FIELDS: [&str; 4] = [
    "litellm_model_table",
    "object_permission",
    "budget_limits",
    "default_team_member_models",
];
pub struct DeletedTeam<'team> {
    pub team: &'team LiteLLMTeamTable,
    pub deleted_at: DateTime<Utc>,
    pub deleted_by: Option<&'team str>,
    pub deleted_by_api_key: Option<&'team str>,
    pub litellm_changed_by: Option<&'team str>,
}
pub fn deleted_records(teams: &[DeletedTeam<'_>]) -> Result<Vec<JsonValue>, TeamDeleteError> {
    let mut records = Vec::with_capacity(teams.len());
    for team in teams {
        records.push(deleted_record(team)?);
    }
    Ok(records)
}
fn deleted_record(entry: &DeletedTeam<'_>) -> Result<JsonValue, TeamDeleteError> {
    let mut value = serde_json::to_value(entry.team)?;
    let JsonValue::Object(fields) = &mut value else {
        return Err(TeamDeleteError::Encode(serde_json::Error::custom(
            "a team row is not a JSON object",
        )));
    };
    fields.insert(
        "deleted_at".to_owned(),
        JsonValue::String(entry.deleted_at.to_rfc3339()),
    );
    let deleted_by = entry
        .deleted_by
        .map_or(JsonValue::Null, |text| JsonValue::String(text.to_owned()));
    fields.insert("deleted_by".to_owned(), deleted_by);
    let deleted_by_api_key = entry
        .deleted_by_api_key
        .map_or(JsonValue::Null, |text| JsonValue::String(text.to_owned()));
    fields.insert("deleted_by_api_key".to_owned(), deleted_by_api_key);
    let litellm_changed_by = entry
        .litellm_changed_by
        .map_or(JsonValue::Null, |text| JsonValue::String(text.to_owned()));
    fields.insert("litellm_changed_by".to_owned(), litellm_changed_by);
    for name in DISCARDED_FIELDS {
        fields.remove(name);
    }
    for name in JSON_ENCODED_FIELDS {
        if let Some(field) = fields.get_mut(name)
            && !field.is_null()
        {
            *field = JsonValue::String(serde_json::to_string(field)?);
        }
    }
    Ok(value)
}
