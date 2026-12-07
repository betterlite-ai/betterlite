use async_trait::async_trait;
use betterlite_auth::auth_team_lookup::error::TeamLookupError;
use betterlite_auth::auth_user_lookup::error::UserLookupError;
use betterlite_auth::membership_load::error::MembershipLoadError;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::team_state::AvailableTeamsDefect;
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use betterlite_db::postgres_store::errors::DbError;
use betterlite_db::team_rows::archived::LiteLLMTeamTableCachedObj;
use betterlite_db::team_rows::decoder::TeamRowError;
use betterlite_db::team_rows::membership::LiteLLMTeamMembership;
use betterlite_db::team_rows::team::{LiteLLMTeamTable, TeamBase};
use betterlite_db::user_repository::RowDecodeError;
use betterlite_server_base::team_access::error::TeamAccessError;
use tracing::error;

use crate::team_state::error::TeamStateError;

// Every way a team-state read can fail; the response stays LiteLLM's generic 500 and the cause goes to the log
#[derive(Debug, thiserror::Error)]
pub enum ReadError {
    #[error("the database session could not be opened")]
    Session(#[source] DbError),
    #[error("the database query failed")]
    Query(#[source] tokio_postgres::Error),
    #[error("the stored row is not readable JSON")]
    Decode(#[source] serde_json::Error),
    #[error("the stored team row did not validate")]
    TeamRow(#[source] TeamRowError),
    #[error("the stored user row did not validate")]
    UserRow(#[source] DbError<RowDecodeError>),
    #[error("the team lookup failed")]
    TeamLookup(#[source] TeamLookupError),
    #[error("the membership lookup failed")]
    MembershipLookup(#[source] MembershipLoadError),
    #[error("the user lookup failed")]
    UserLookup(#[source] UserLookupError),
    #[error("the team access check failed")]
    Access(#[source] TeamAccessError),
    #[error("the read has no data source in this server")]
    Unavailable,
    #[error("the configured available_teams setting is invalid")]
    Config(#[source] AvailableTeamsDefect),
}

impl From<ReadError> for TeamStateError {
    fn from(source: ReadError) -> Self {
        // the caller sees Internal server error; the source chain stays in the log
        error!(error = ?source, "a team state read failed");
        Self::internal()
    }
}

// The reads team_member_me makes: B737's team lookup, B2318's membership load and B736's user load.
#[async_trait]
pub trait MemberMeReads: Send + Sync {
    // prisma_client is not None; a false store is the route built without a database URL
    fn connected(&self) -> bool;
    async fn team(&self, team_id: &str) -> Result<Option<LiteLLMTeamTableCachedObj>, ReadError>;
    async fn membership(
        &self,
        user_id: &str,
        team_id: &str,
    ) -> Result<Option<LiteLLMTeamMembership>, ReadError>;
    async fn user(&self, user_id: &str) -> Result<Option<LiteLLMUserTable>, ReadError>;
}

// What block_team and unblock_team do: a plain team row read, B800's access check and the blocked write.
#[async_trait]
pub trait BlockStore: Send + Sync {
    fn connected(&self) -> bool;
    async fn record(&self, team_id: &str) -> Result<Option<LiteLLMTeamTable>, ReadError>;
    async fn set_blocked(
        &self,
        team_id: &str,
        blocked: bool,
    ) -> Result<Option<LiteLLMTeamTable>, ReadError>;
    async fn allowed(
        &self,
        caller: &UserAPIKeyAuth,
        team: &TeamBase<String>,
    ) -> Result<bool, ReadError>;
}

// What list_available_teams reads: the caller's row and the configured teams that still exist.
#[async_trait]
pub trait AvailableReads: Send + Sync {
    fn connected(&self) -> bool;
    async fn user(&self, user_id: Option<&str>) -> Result<Option<LiteLLMUserTable>, ReadError>;
    async fn teams_by_ids(&self, team_ids: &[String]) -> Result<Vec<LiteLLMTeamTable>, ReadError>;
}
