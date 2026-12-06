use betterlite_auth::auth_invalidation::error::InvalidationError;
use betterlite_auth::user_roles::UserRole;
use betterlite_db::team_rows::archived::LiteLLMTeamTableCachedObj;
use betterlite_db::team_rows::membership::LiteLLMTeamMembership;
use betterlite_server_base::team_access::caller::TeamCaller;
use rust_decimal::Decimal;
use serde::Serialize;

use super::error::{ResetDatabaseError, ResetError};
use super::ports::{
    ResetAccess, ResetInvalidation, ResetMembershipDb, ResetTeamDefaults, ResetTeams,
};
use super::value::{ResetTarget, membership_max_budget, membership_spend, validate_reset_spend};

// reset_team_member_spend_fn's dict, in its field order
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SpendResetResponse {
    pub team_id: String,
    pub user_id: String,
    #[serde(serialize_with = "rust_decimal::serde::arbitrary_precision::serialize")]
    pub spend: Decimal,
    #[serde(serialize_with = "rust_decimal::serde::arbitrary_precision::serialize")]
    pub previous_spend: Decimal,
    #[serde(serialize_with = "rust_decimal::serde::arbitrary_precision_option::serialize")]
    pub max_budget: Option<Decimal>,
}

// TeamMemberResetBudgetResponse
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BudgetResetResponse {
    pub team_id: String,
    pub user_id: String,
    pub budget_id: Option<String>,
    pub previous_budget_id: Option<String>,
    pub budget_source: String,
}

// The two handlers' collaborators; the caller's identity arrives separately as the TeamCaller.
pub struct MemberResets<'resets> {
    // None is prisma_client None, checked before any other collaborator runs
    pub database: Option<&'resets dyn ResetMembershipDb>,
    pub teams: &'resets dyn ResetTeams,
    pub access: &'resets dyn ResetAccess,
    pub defaults: &'resets dyn ResetTeamDefaults,
    pub invalidation: &'resets dyn ResetInvalidation,
}

impl MemberResets<'_> {
    // The ordered checks, the one spend write, then the counter publication only reset_spend makes.
    pub async fn reset_spend(
        &self,
        caller: &TeamCaller,
        team_id: &str,
        user_id: &str,
        target: ResetTarget,
    ) -> Result<SpendResetResponse, ResetError> {
        let database = self.open_database()?;
        self.team_with_access(caller, team_id).await?;
        if caller.user_id.as_deref() == Some(user_id)
            && caller.user_role != Some(UserRole::ProxyAdmin)
        {
            return Err(ResetError::SelfReset);
        }
        let membership = membership(database, user_id, team_id, true).await?;
        let reset_to = validate_reset_spend(target, &membership)?;
        let previous_spend = membership_spend(&membership);
        database
            .set_spend(user_id, team_id, reset_to)
            .await
            .map_err(database_error)?;
        self.invalidation
            .member_spend(user_id, team_id, Some(reset_to))
            .await
            .map_err(invalidation_error)?;
        Ok(SpendResetResponse {
            team_id: team_id.to_owned(),
            user_id: user_id.to_owned(),
            spend: reset_to,
            previous_spend,
            max_budget: membership_max_budget(&membership),
        })
    }

    // The same checks minus the self check, then the inherited default or a disconnect; spend is untouched.
    pub async fn reset_budget(
        &self,
        caller: &TeamCaller,
        team_id: &str,
        user_id: &str,
    ) -> Result<BudgetResetResponse, ResetError> {
        let database = self.open_database()?;
        let team = self.team_with_access(caller, team_id).await?;
        let membership = membership(database, user_id, team_id, false).await?;
        let budget_id = existing_team_default_budget_id(self.defaults, database, &team).await?;
        database
            .set_budget_id(user_id, team_id, budget_id.as_deref())
            .await
            .map_err(database_error)?;
        self.invalidation
            .member_spend(user_id, team_id, None)
            .await
            .map_err(invalidation_error)?;
        let budget_source = self
            .defaults
            .budget_source(budget_id.as_deref(), budget_id.as_deref());
        Ok(BudgetResetResponse {
            team_id: team_id.to_owned(),
            user_id: user_id.to_owned(),
            budget_id,
            previous_budget_id: membership.budget_id,
            budget_source,
        })
    }

    fn open_database(&self) -> Result<&dyn ResetMembershipDb, ResetError> {
        self.database.ok_or(ResetError::NoDatabase)
    }

    // get_team_object(check_db_only=True), then the team/org admin gate
    async fn team_with_access(
        &self,
        caller: &TeamCaller,
        team_id: &str,
    ) -> Result<LiteLLMTeamTableCachedObj, ResetError> {
        let team = self.teams.team(team_id).await?;
        if !self.access.allows(caller, &team).await? {
            return Err(ResetError::AccessDenied);
        }
        Ok(team)
    }
}

// _existing_team_default_budget_id: the metadata's id only when its row exists
async fn existing_team_default_budget_id(
    defaults: &dyn ResetTeamDefaults,
    database: &dyn ResetMembershipDb,
    team: &LiteLLMTeamTableCachedObj,
) -> Result<Option<String>, ResetError> {
    let Some(budget_id) = defaults.default_budget_id(team) else {
        return Ok(None);
    };
    let exists = database
        .budget_exists(&budget_id)
        .await
        .map_err(database_error)?;
    Ok(exists.then_some(budget_id))
}

async fn membership(
    database: &dyn ResetMembershipDb,
    user_id: &str,
    team_id: &str,
    with_budget: bool,
) -> Result<LiteLLMTeamMembership, ResetError> {
    database
        .membership(user_id, team_id, with_budget)
        .await
        .map_err(database_error)?
        .ok_or_else(|| ResetError::NotAMember {
            user_id: user_id.to_owned(),
            team_id: team_id.to_owned(),
        })
}

fn database_error(error: ResetDatabaseError) -> ResetError {
    ResetError::Database {
        message: error.to_string(),
    }
}

// Only the failed Redis counter write is LiteLLM's 503; every other cache fault is an uncaught 500.
fn invalidation_error(error: InvalidationError) -> ResetError {
    match error {
        InvalidationError::SpendResetUnavailable(_source) => ResetError::SpendResetUnavailable,
        other => ResetError::Database {
            message: other.to_string(),
        },
    }
}
