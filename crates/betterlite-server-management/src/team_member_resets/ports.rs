use async_trait::async_trait;
use betterlite_auth::auth_invalidation::error::InvalidationError;
use betterlite_auth::auth_team_lookup::error::TeamLookupError;
use betterlite_db::team_rows::archived::LiteLLMTeamTableCachedObj;
use betterlite_db::team_rows::membership::LiteLLMTeamMembership;
use betterlite_server_base::team_access::caller::TeamCaller;
use betterlite_server_base::team_access::error::TeamAccessError;
use rust_decimal::Decimal;

use super::error::ResetDatabaseError;

// auth_checks.py get_team_object(check_db_only=True): B737's writer read and its own exceptions
#[async_trait]
pub trait ResetTeams: Send + Sync {
    async fn team(&self, team_id: &str) -> Result<LiteLLMTeamTableCachedObj, TeamLookupError>;
}

// get_team_access().allows(user_api_key_dict, team_obj, TEAM_OR_ORG_ADMIN)
#[async_trait]
pub trait ResetAccess: Send + Sync {
    async fn allows(
        &self,
        caller: &TeamCaller,
        team: &LiteLLMTeamTableCachedObj,
    ) -> Result<bool, TeamAccessError>;
}

// _team_membership_db(prisma_client)'s find_unique, update and the budget row's find_unique
#[async_trait]
pub trait ResetMembershipDb: Send + Sync {
    async fn membership(
        &self,
        user_id: &str,
        team_id: &str,
        with_budget: bool,
    ) -> Result<Option<LiteLLMTeamMembership>, ResetDatabaseError>;

    async fn set_spend(
        &self,
        user_id: &str,
        team_id: &str,
        spend: Decimal,
    ) -> Result<(), ResetDatabaseError>;

    async fn set_budget_id(
        &self,
        user_id: &str,
        team_id: &str,
        budget_id: Option<&str>,
    ) -> Result<(), ResetDatabaseError>;

    async fn budget_exists(&self, budget_id: &str) -> Result<bool, ResetDatabaseError>;
}

// B10151's two metadata helpers, which this task calls rather than owns
pub trait ResetTeamDefaults: Send + Sync {
    fn default_budget_id(&self, team: &LiteLLMTeamTableCachedObj) -> Option<String>;

    fn budget_source(&self, budget_id: Option<&str>, default_budget_id: Option<&str>) -> String;
}

// invalidate_team_member_spend_state with and without new_spend; B734 owns the counter semantics
#[async_trait]
pub trait ResetInvalidation: Send + Sync {
    async fn member_spend(
        &self,
        user_id: &str,
        team_id: &str,
        new_spend: Option<Decimal>,
    ) -> Result<(), InvalidationError>;
}
