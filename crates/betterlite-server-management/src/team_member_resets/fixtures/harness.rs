use betterlite_db::team_rows::archived::LiteLLMTeamTableCachedObj;
use betterlite_db::team_rows::membership::LiteLLMTeamMembership;
use betterlite_server_base::team_access::caller::TeamCaller;

use crate::team_member_resets::error::ResetError;
use crate::team_member_resets::ports::ResetMembershipDb;
use crate::team_member_resets::service::{BudgetResetResponse, MemberResets, SpendResetResponse};
use crate::team_member_resets::value::ResetTarget;

use super::fakes::{FakeAccess, FakeDb, FakeDefaults, FakeInvalidation, FakeTeams};

// Every collaborator a test or helper drives, and the service over them.
pub struct Harness {
    pub teams: FakeTeams,
    pub access: FakeAccess,
    pub db: FakeDb,
    pub defaults: FakeDefaults,
    pub invalidation: FakeInvalidation,
    pub database: bool,
}

impl Harness {
    #[must_use]
    pub fn new(
        team: Option<LiteLLMTeamTableCachedObj>,
        membership: Option<LiteLLMTeamMembership>,
    ) -> Self {
        Self {
            teams: FakeTeams::new(team),
            access: FakeAccess::new(true),
            db: FakeDb::new(membership),
            defaults: FakeDefaults::new(None),
            invalidation: FakeInvalidation::new(),
            database: true,
        }
    }

    pub async fn spend(
        &self,
        caller: &TeamCaller,
        team_id: &str,
        user_id: &str,
        target: ResetTarget,
    ) -> Result<SpendResetResponse, ResetError> {
        let database: Option<&dyn ResetMembershipDb> = self.database.then_some(&self.db);
        let resets = MemberResets {
            database,
            teams: &self.teams,
            access: &self.access,
            defaults: &self.defaults,
            invalidation: &self.invalidation,
        };
        resets.reset_spend(caller, team_id, user_id, target).await
    }

    pub async fn budget(
        &self,
        caller: &TeamCaller,
        team_id: &str,
        user_id: &str,
    ) -> Result<BudgetResetResponse, ResetError> {
        let database: Option<&dyn ResetMembershipDb> = self.database.then_some(&self.db);
        let resets = MemberResets {
            database,
            teams: &self.teams,
            access: &self.access,
            defaults: &self.defaults,
            invalidation: &self.invalidation,
        };
        resets.reset_budget(caller, team_id, user_id).await
    }
}
