use axum::http::StatusCode;
use betterlite_config::sections::team_state::AvailableTeams;
use betterlite_db::team_rows::team::LiteLLMTeamTable;

use crate::team_state::error::{self, TeamStateError};
use crate::team_state::ports::{AvailableReads, ReadError};

pub struct AvailableTeamsRequest<'request> {
    pub available_teams: &'request AvailableTeams,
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
    let configured = match request.available_teams {
        AvailableTeams::Absent => return Ok(Vec::new()),
        AvailableTeams::Configured(teams) => teams,
        AvailableTeams::Invalid(defect) => {
            return Err(TeamStateError::from(ReadError::Config(defect.clone())));
        }
    };
    let Some(user) = reads.user(request.caller_user_id).await? else {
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
        .map_err(TeamStateError::from)
}
