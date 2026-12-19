use async_trait::async_trait;
use betterlite_db::team_rows::team::LiteLLMTeamTable;
use betterlite_server_management::team_lists::legacy::TeamListResponseObject;
use betterlite_server_management::user_info::teams::{
    TeamAnswer, TeamServiceError, UserInfoTeamList,
};

use super::Call;

// the scripted B813 team service: the listed projections, or the one failure V1 re-raises
pub(super) struct FakeTeams {
    listed: Vec<LiteLLMTeamTable>,
    failure: Option<String>,
}

impl FakeTeams {
    pub(super) fn new(call: &Call) -> Self {
        Self {
            listed: call.listed_teams.clone(),
            failure: call.listed_failure.clone(),
        }
    }
}

#[async_trait]
impl UserInfoTeamList for FakeTeams {
    async fn list_team(&self, _user_id: Option<&str>) -> Result<TeamAnswer, TeamServiceError> {
        if let Some(message) = &self.failure {
            return Err(TeamServiceError::Message(message.clone()));
        }
        let entries = self
            .listed
            .iter()
            .map(|team| TeamListResponseObject {
                team: team.clone(),
                team_memberships: Vec::new(),
                keys: Vec::new(),
            })
            .collect();
        Ok(TeamAnswer::List(entries))
    }
}
