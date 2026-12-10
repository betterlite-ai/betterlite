use std::collections::BTreeMap;

use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::team_rows::team::LiteLLMTeamTable;

use crate::team_request_contracts::shared::RequestProjection;
use crate::team_request_contracts::update::{PatchTeamRequest, UpdateTeamRequest};
use crate::team_update::steps::DB_NOT_CONNECTED_ERROR;

pub mod effects;
pub mod error;

mod tests;

use effects::{TeamMergePatchCaller, TeamMergePatchEffects};
use error::TeamMergePatchError;

// patch_team: the database, then the path, then the metadata merge, then the B806 executor.
pub async fn patch_team(
    team_id: &str,
    request: PatchTeamRequest,
    caller: &TeamMergePatchCaller<'_>,
    effects: &dyn TeamMergePatchEffects,
) -> Result<LiteLLMTeamTable, TeamMergePatchError> {
    ensure_database(effects)?;
    ensure_body_team_id_matches_path(team_id, request.team_id.as_deref())?;
    let supplied = request
        .supplied()
        .map_err(|error| TeamMergePatchError::failure(None, &error.to_string()))?;
    let JsonData::Object(mut fields) = supplied else {
        return Err(TeamMergePatchError::failure(
            None,
            "the team patch did not project to an object",
        ));
    };
    merge_stored_metadata(team_id, &mut fields, effects).await?;
    fields.insert("team_id".to_owned(), JsonData::String(team_id.to_owned()));
    let update = UpdateTeamRequest::from_value(&JsonData::Object(fields))
        .map_err(|error| TeamMergePatchError::failure(None, &error.to_string()))?;
    let response = effects.execute(&update, caller).await?;
    Ok(response.data)
}

fn ensure_database(effects: &dyn TeamMergePatchEffects) -> Result<(), TeamMergePatchError> {
    if effects.database_connected() {
        return Ok(());
    }
    Err(TeamMergePatchError::http(500, DB_NOT_CONNECTED_ERROR))
}

// a body team_id must name the same team as the path; an absent or null one passes
fn ensure_body_team_id_matches_path(
    team_id: &str,
    body_team_id: Option<&str>,
) -> Result<(), TeamMergePatchError> {
    let Some(body_team_id) = body_team_id else {
        return Ok(());
    };
    if body_team_id == team_id {
        return Ok(());
    }
    Err(TeamMergePatchError::http(
        400,
        &format!("team_id in body ({body_team_id}) does not match team_id in path ({team_id})"),
    ))
}

// metadata is the one field that reads the stored row; every other field goes straight to update_team
async fn merge_stored_metadata(
    team_id: &str,
    fields: &mut BTreeMap<String, JsonData>,
    effects: &dyn TeamMergePatchEffects,
) -> Result<(), TeamMergePatchError> {
    let Some(patch_metadata) = fields.get("metadata").cloned() else {
        return Ok(());
    };
    let Some(stored) = effects.find_team_metadata(team_id).await? else {
        return Err(TeamMergePatchError::http(
            404,
            &format!("Team not found, passed team_id={team_id}"),
        ));
    };
    // a stored value that is not a dictionary merges against {}, exactly as isinstance(metadata, dict) reads it
    let existing = match stored {
        JsonData::Object(entries) => JsonData::Object(entries),
        JsonData::Null
        | JsonData::Bool(_)
        | JsonData::Number(_)
        | JsonData::String(_)
        | JsonData::Array(_) => JsonData::Object(BTreeMap::new()),
    };
    let merged = effects.merge_metadata(&existing, &patch_metadata)?;
    fields.insert("metadata".to_owned(), merged);
    Ok(())
}
