use async_trait::async_trait;
use betterlite_auth::auth_team_lookup::lookup::{TeamRequest, TeamSource};
use betterlite_auth::auth_team_lookup::team::get_team_object;
use betterlite_auth::auth_user_lookup::lookup::UserLookupRequest;
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use betterlite_db::team_rows::archived::LiteLLMTeamTableCachedObj;
use betterlite_db::team_rows::membership::LiteLLMTeamMembership;
use betterlite_server_management::team_state::ports::{MemberMeReads, ReadError};

use super::LiveDeps;

#[async_trait]
impl MemberMeReads for LiveDeps {
    fn connected(&self) -> bool {
        self.stores.is_some()
    }

    async fn team(&self, team_id: &str) -> Result<Option<LiteLLMTeamTableCachedObj>, ReadError> {
        let Some(teams) = self.teams.as_deref() else {
            return Err(ReadError::Unavailable);
        };
        get_team_object(
            teams,
            TeamRequest {
                team_id,
                source: TeamSource::CacheThenDatabase,
                team_id_upsert: false,
            },
        )
        .await
        .map(Some)
        .map_err(ReadError::TeamLookup)
    }

    async fn membership(
        &self,
        user_id: &str,
        team_id: &str,
    ) -> Result<Option<LiteLLMTeamMembership>, ReadError> {
        self.memberships
            .as_deref()
            .ok_or(ReadError::Unavailable)?
            .get_team_membership(Some(user_id), Some(team_id))
            .await
            .map_err(ReadError::MembershipLookup)
    }

    async fn user(&self, user_id: &str) -> Result<Option<LiteLLMUserTable>, ReadError> {
        let lookup = self
            .state
            .auth_key_validation
            .user_lookup(&self.state, Some(&self.tasks))
            .ok_or(ReadError::Unavailable)?;
        let request = UserLookupRequest {
            user_id: Some(user_id),
            sso_user_id: None,
            user_email: None,
            user_id_upsert: false,
            check_db_only: None,
        };
        lookup
            .get_user_object(request)
            .await
            .map_err(ReadError::UserLookup)
    }
}
