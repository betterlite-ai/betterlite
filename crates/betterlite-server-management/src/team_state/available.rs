use axum::http::StatusCode;
use betterlite_db::team_rows::team::LiteLLMTeamTable;

use crate::team_state::error::{self, TeamStateError};
use crate::team_state::ports::AvailableReads;

pub struct AvailableTeamsRequest<'request> {
    pub available_teams: Option<&'request [String]>,
    pub caller_user_id: Option<&'request str>,
}

// team_endpoints.py list_available_teams: database, the configured list, the caller row, then the remaining teams
pub async fn list_available_teams<Reads>(
    reads: &Reads,
    request: AvailableTeamsRequest<'_>,
) -> Result<Vec<LiteLLMTeamTable>, TeamStateError>
where
    Reads: AvailableReads + ?Sized,
{
    if !reads.connected() {
        return Err(TeamStateError::detail_error(
            StatusCode::BAD_REQUEST,
            error::DB_NOT_CONNECTED_AVAILABLE.to_owned(),
        ));
    }
    let Some(configured) = request.available_teams else {
        return Ok(Vec::new());
    };
    let user = reads
        .user(request.caller_user_id)
        .await
        .map_err(|()| TeamStateError::internal())?;
    let Some(user) = user else {
        return Err(TeamStateError::detail_error(
            StatusCode::NOT_FOUND,
            error::USER_NOT_FOUND.to_owned(),
        ));
    };
    let remaining: Vec<String> = configured
        .iter()
        .filter(|team_id| !user.teams.contains(team_id))
        .cloned()
        .collect();
    reads
        .teams_by_ids(&remaining)
        .await
        .map_err(|()| TeamStateError::internal())
}
