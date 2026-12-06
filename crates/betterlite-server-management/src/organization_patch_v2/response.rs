use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::team_repository::decoder::{TeamRecord, TeamRecordError, decode_team_record};
use betterlite_db::team_rows::team::LiteLLMTeamTable;
use betterlite_models::decisions::Json;

use crate::member_request_contracts::organization::OrganizationTableWithMembers;

use super::error::PatchError;
use super::projection::to_json_data;
use super::store::RawUpdate;

// The include rows and the org row as the declared response model asks for them: mapping columns
// written through jsonify_object come back as JSON text, so each one is parsed back into an object.
pub fn assemble(raw: RawUpdate) -> Result<OrganizationTableWithMembers, PatchError> {
    let mut organization = mapping_fields(raw.organization, &["metadata"])?;
    let budget = match raw.budget {
        Some(budget) => mapping_fields(budget, &["model_max_budget"])?,
        None => JsonData::Null,
    };
    let teams = team_rows(raw.teams)?;
    let JsonData::Object(fields) = &mut organization else {
        return Err(PatchError::RowShape);
    };
    fields.insert(String::from("members"), JsonData::Array(raw.members));
    fields.insert(String::from("teams"), JsonData::Array(teams));
    fields.insert(String::from("litellm_budget_table"), budget);
    let text = serde_json::to_string(&organization)?;
    let value: Json = serde_json::from_str(&text)?;
    OrganizationTableWithMembers::from_value(&value).map_err(PatchError::ResponseRow)
}

fn mapping_fields(value: JsonData, names: &[&str]) -> Result<JsonData, PatchError> {
    let JsonData::Object(mut fields) = value else {
        return Err(PatchError::RowShape);
    };
    for name in names {
        let Some(stored) = fields.get(*name) else {
            continue;
        };
        let repaired = stored_mapping(stored)?;
        fields.insert((*name).to_owned(), repaired);
    }
    Ok(JsonData::Object(fields))
}

fn stored_mapping(value: &JsonData) -> Result<JsonData, PatchError> {
    let JsonData::String(text) = value else {
        return Ok(value.clone());
    };
    let parsed: JsonData = serde_json::from_str(text)?;
    if matches!(parsed, JsonData::Object(_) | JsonData::Null) {
        return Ok(parsed);
    }
    Err(PatchError::MappingShape)
}

// A stored team row goes through the same decoder every team read uses: six columns may hold JSON text.
fn team_rows(teams: Vec<JsonData>) -> Result<Vec<JsonData>, PatchError> {
    let mut decoded = Vec::with_capacity(teams.len());
    for team in teams {
        let text = serde_json::to_string(&team)?;
        let record = TeamRecord::parse(text.as_bytes())?.ok_or(TeamRecordError::NotAnObject)?;
        let table: LiteLLMTeamTable =
            decode_team_record(Some(&record))?.ok_or(TeamRecordError::NotAnObject)?;
        decoded.push(to_json_data(&table)?);
    }
    Ok(decoded)
}
