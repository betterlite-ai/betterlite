use std::sync::Arc;

use betterlite_auth::agent_caller::reads::CallerReads;
use betterlite_auth::auth_team_lookup::error::TeamLookupError;
use betterlite_auth::auth_team_lookup::lookup::{TeamLookup, TeamRequest, TeamSource};
use betterlite_auth::auth_team_lookup::team::get_team_object;
use betterlite_auth::auth_user_lookup::error::UserLookupError;
use betterlite_auth::auth_user_lookup::lookup::{UserLookup, UserLookupRequest};
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use betterlite_db::team_rows::archived::LiteLLMTeamTableCachedObj;

// B4778's caller reads; central_auth_checks' B885 grant reads make the same two calls through these functions
#[derive(Clone)]
pub struct ServerCallerReads {
    pub teams: Arc<TeamLookup>,
    pub users: Arc<UserLookup>,
}

impl CallerReads for ServerCallerReads {
    async fn team(&self, team_id: &str) -> Result<LiteLLMTeamTableCachedObj, TeamLookupError> {
        team_by_id(&self.teams, team_id).await
    }

    async fn user(&self, user_id: &str) -> Result<Option<LiteLLMUserTable>, UserLookupError> {
        user_by_id(&self.users, user_id).await
    }
}

// get_team_object with its default flags: the cache, then the reader, and no team_id_upsert
pub(crate) async fn team_by_id(
    teams: &TeamLookup,
    team_id: &str,
) -> Result<LiteLLMTeamTableCachedObj, TeamLookupError> {
    let request = TeamRequest {
        team_id,
        source: TeamSource::CacheThenDatabase,
        team_id_upsert: false,
    };
    get_team_object(teams, request).await
}

// get_user_object(user_id) with user_id_upsert false, no sso id, no email and check_db_only unset
pub(crate) async fn user_by_id(
    users: &UserLookup,
    user_id: &str,
) -> Result<Option<LiteLLMUserTable>, UserLookupError> {
    let request = UserLookupRequest {
        user_id: Some(user_id),
        sso_user_id: None,
        user_email: None,
        user_id_upsert: false,
        check_db_only: None,
    };
    users.get_user_object(request).await
}
