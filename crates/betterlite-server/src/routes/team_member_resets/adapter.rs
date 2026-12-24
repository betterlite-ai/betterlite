use std::sync::Arc;

use async_trait::async_trait;
use betterlite_auth::auth_invalidation::AuthInvalidation;
use betterlite_auth::auth_invalidation::error::InvalidationError;
use betterlite_auth::auth_invalidation::registry::MembershipInflight;
use betterlite_auth::auth_team_lookup::error::TeamLookupError;
use betterlite_cache::backend::BackendError;
use betterlite_db::team_rows::archived::LiteLLMTeamTableCachedObj;
use betterlite_server_base::team_access::access::{TEAM_OR_ORG_ADMIN, TeamAccess};
use betterlite_server_base::team_access::caller::TeamCaller;
use betterlite_server_base::team_access::error::TeamAccessError;
use betterlite_server_management::team_member_resets::ports::{
    ResetAccess, ResetInvalidation, ResetTeamDefaults, ResetTeams,
};
use betterlite_server_spend::team_budget_source::{
    TeamMemberBudgetSource, member_budget_source, team_default_budget_id,
};
use rust_decimal::Decimal;

use crate::state::ServerState;
use crate::state::auth_key_lookup::Slot;

// B734's invalidate_team_member_spend, over the slot's shared writer with the membership in-flight registry this route owns.
pub(super) struct GatewaySpendReset {
    pub(super) invalidation: Option<Arc<AuthInvalidation>>,
    inflight: MembershipInflight<()>,
}

impl GatewaySpendReset {
    #[cfg_attr(test, mutants::skip)]
    pub(super) fn new(state: &Arc<ServerState>) -> Self {
        Self {
            invalidation: Slot::composed(&state.auth_key_lookup)
                .map(|composed| Arc::clone(&composed.invalidation)),
            inflight: MembershipInflight::default(),
        }
    }
}

#[async_trait]
#[cfg_attr(test, mutants::skip)]
impl ResetInvalidation for GatewaySpendReset {
    async fn member_spend(
        &self,
        user_id: &str,
        team_id: &str,
        new_spend: Option<Decimal>,
    ) -> Result<(), InvalidationError> {
        let Some(invalidation) = self.invalidation.as_ref() else {
            return Err(InvalidationError::Memory(Box::new(
                BackendError::Unsupported("the spend counter cache is not built"),
            )));
        };
        invalidation
            .invalidate_team_member_spend(&self.inflight, user_id, team_id, new_spend)
            .await
    }
}

// B800 over the server's user lookup; a lookup the server has not built denies every caller.
pub(super) struct LookupAccess {
    pub(super) access: Option<TeamAccess>,
}

#[async_trait]
#[cfg_attr(test, mutants::skip)]
impl ResetAccess for LookupAccess {
    async fn allows(
        &self,
        caller: &TeamCaller,
        team: &LiteLLMTeamTableCachedObj,
    ) -> Result<bool, TeamAccessError> {
        let Some(access) = self.access.as_ref() else {
            return Ok(false);
        };
        access
            .allows(caller, &team.team.fields.base, &TEAM_OR_ORG_ADMIN)
            .await
    }
}

// B10151's metadata view and budget source, which this task calls rather than owns.
pub(super) struct BudgetDefaults;

#[cfg_attr(test, mutants::skip)]
impl ResetTeamDefaults for BudgetDefaults {
    fn default_budget_id(&self, team: &LiteLLMTeamTableCachedObj) -> Option<String> {
        team_default_budget_id(team.team.fields.base.metadata.as_ref()).map(str::to_owned)
    }

    fn budget_source(&self, budget_id: Option<&str>, default_budget_id: Option<&str>) -> String {
        match member_budget_source(budget_id, default_budget_id) {
            TeamMemberBudgetSource::TeamDefault => "team_default".to_owned(),
            TeamMemberBudgetSource::Custom => "custom".to_owned(),
            TeamMemberBudgetSource::NoBudget => "none".to_owned(),
        }
    }
}

// The team read only runs after the database check, so the no-database answer is B737's own.
pub(super) struct MissingTeams;

pub(super) static MISSING_TEAMS: MissingTeams = MissingTeams;

#[async_trait]
#[cfg_attr(test, mutants::skip)]
impl ResetTeams for MissingTeams {
    async fn team(&self, _team_id: &str) -> Result<LiteLLMTeamTableCachedObj, TeamLookupError> {
        Err(TeamLookupError::NoDatabase)
    }
}
