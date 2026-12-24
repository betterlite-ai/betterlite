use std::sync::Arc;

use betterlite_auth::agent_caller::reads::CallerReads;
use betterlite_auth::auth_team_lookup::error::TeamLookupError;
use betterlite_auth::auth_user_lookup::error::UserLookupError;
use betterlite_auth::model_grant_intersection::sources::GrantSources;
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use betterlite_db::team_rows::archived::LiteLLMTeamTableCachedObj;

// central_auth_checks' B885 reads already make B737's default get_team_object and B736's no-upsert get_user_object
#[derive(Clone)]
pub struct ServerCallerReads {
    pub reads: Arc<dyn GrantSources>,
}

impl CallerReads for ServerCallerReads {
    async fn team(&self, team_id: &str) -> Result<LiteLLMTeamTableCachedObj, TeamLookupError> {
        self.reads.team_object(team_id).await
    }

    async fn user(&self, user_id: &str) -> Result<Option<LiteLLMUserTable>, UserLookupError> {
        self.reads.user_object(user_id).await
    }
}
