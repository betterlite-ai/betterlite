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
    if !effects.database_connected() {
        return Err(TeamMergePatchError::http(500, DB_NOT_CONNECTED_ERROR));
    }
    if let Some(body_team_id) = request.team_id.as_deref()
        && body_team_id != team_id
    {
        return Err(TeamMergePatchError::http(
            400,
            &format!("team_id in body ({body_team_id}) does not match team_id in path ({team_id})"),
        ));
    }
    let supplied = request
        .supplied()
        .map_err(|error| TeamMergePatchError::failure(None, &error.to_string()))?;
    let JsonData::Object(mut fields) = supplied else {
        return Err(TeamMergePatchError::failure(
            None,
            "the team patch did not project to an object",
        ));
    };
    if let Some(patch_metadata) = fields.get("metadata").cloned() {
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
    }
    fields.insert("team_id".to_owned(), JsonData::String(team_id.to_owned()));
    let update = UpdateTeamRequest::from_value(&JsonData::Object(fields))
        .map_err(|error| TeamMergePatchError::failure(None, &error.to_string()))?;
    let response = effects.execute(&update, caller).await?;
    Ok(response.data)
}
