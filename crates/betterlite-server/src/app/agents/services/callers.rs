use std::sync::Arc;

use betterlite_auth::agent_caller::reads::CallerReads;
use betterlite_auth::auth_key_lookup::permission::PermissionSource;
use betterlite_auth::auth_team_lookup::error::TeamLookupError;
use betterlite_auth::auth_team_lookup::lookup::TeamLookup;
use betterlite_auth::auth_team_lookup::team::get_team_by_id;
use betterlite_auth::auth_user_lookup::error::UserLookupError;
use betterlite_auth::auth_user_lookup::lookup::UserLookup;
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use betterlite_db::team_rows::archived::LiteLLMTeamTableCachedObj;

// user_lookup builds no lookup when its redaction patterns fail to compile
#[derive(Debug, thiserror::Error)]
#[error("the user lookup is unavailable: its secret redaction patterns failed to build")]
pub struct NoUserLookup;

// B4778's caller reads over get_team_object and get_user_object with their default flags
#[derive(Clone)]
pub struct ServerCallerReads {
    pub teams: Arc<TeamLookup>,
    pub users: Option<Arc<UserLookup>>,
    pub(super) permissions: Option<Arc<PermissionSource>>,
}

impl ServerCallerReads {
    pub(super) fn new(teams: Arc<TeamLookup>, users: Option<Arc<UserLookup>>) -> Self {
        let permissions = teams.database.as_ref().map(|database| {
            Arc::new(PermissionSource {
                cache: Arc::clone(&teams.permission_cache),
                normal: Arc::clone(&database.permission_reader),
                writer: Arc::clone(&database.permission_writer),
            })
        });
        Self {
            teams,
            users,
            permissions,
        }
    }
}

impl CallerReads for ServerCallerReads {
    async fn team(&self, team_id: &str) -> Result<LiteLLMTeamTableCachedObj, TeamLookupError> {
        get_team_by_id(&self.teams, team_id).await
    }

    // a missing lookup fails the read: answering no user would drop the caller's user ceiling
    async fn user(&self, user_id: &str) -> Result<Option<LiteLLMUserTable>, UserLookupError> {
        let Some(users) = self.users.as_deref() else {
            return Err(UserLookupError::Unavailable(Box::new(NoUserLookup)));
        };
        users.get_user_by_id(user_id).await
    }
}
