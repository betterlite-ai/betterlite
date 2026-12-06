use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use betterlite_db::team_rows::archived::LiteLLMTeamTableCachedObj;
use betterlite_db::team_rows::membership::LiteLLMTeamMembership;
use betterlite_db::team_rows::team::{LiteLLMTeamTable, TeamBase};

// The reads team_member_me makes: B737's team lookup, B2318's membership load and B736's user load.
#[async_trait]
pub trait MemberMeReads: Send + Sync {
    // prisma_client is not None; a false store is the route built without a database URL
    fn connected(&self) -> bool;
    async fn team(&self, team_id: &str) -> Result<Option<LiteLLMTeamTableCachedObj>, ()>;
    async fn membership(
        &self,
        user_id: &str,
        team_id: &str,
    ) -> Result<Option<LiteLLMTeamMembership>, ()>;
    async fn user(&self, user_id: &str) -> Result<Option<LiteLLMUserTable>, ()>;
}

// What block_team and unblock_team do: a plain team row read, B800's access check and the blocked write.
#[async_trait]
pub trait BlockStore: Send + Sync {
    fn connected(&self) -> bool;
    async fn record(&self, team_id: &str) -> Result<Option<LiteLLMTeamTable>, ()>;
    async fn set_blocked(
        &self,
        team_id: &str,
        blocked: bool,
    ) -> Result<Option<LiteLLMTeamTable>, ()>;
    async fn allowed(&self, caller: &UserAPIKeyAuth, team: &TeamBase<String>) -> Result<bool, ()>;
}

// What list_available_teams reads: the caller's row and the configured teams that still exist.
#[async_trait]
pub trait AvailableReads: Send + Sync {
    fn connected(&self) -> bool;
    async fn user(&self, user_id: Option<&str>) -> Result<Option<LiteLLMUserTable>, ()>;
    async fn teams_by_ids(&self, team_ids: &[String]) -> Result<Vec<LiteLLMTeamTable>, ()>;
}
