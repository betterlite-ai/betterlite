mod plan;

use std::collections::BTreeMap;

use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_db::team_rows::team::LiteLLMTeamTable;
use betterlite_server_base::audit_events::identity::CallerIdentity;
use betterlite_server_base::team_access::access::{TEAM_OR_ORG_ADMIN, TeamAccess};
use betterlite_server_base::team_access::caller::TeamCaller;

use self::plan::{Batch, Written, budgets_of, shared_budget_ids, team_default_max_budget, writes};
use super::caller::{caller_identity, forbidden_detail};
use super::error::TeamMemberBudgetError;
use super::ports::{
    MemberBudgetAudit, MemberBudgetAuditEntry, MemberBudgetTeamSource, MemberBudgetTransaction,
    MemberBudgetTransactions, MemberSpendInvalidation, TeamBudgetDefaults,
};
use super::projection::limits_audit_value;
use crate::team_problems::{forbidden, team_not_found};
use crate::team_request_contracts::bulk_members::{
    TeamMemberBudgetPatch, TeamMemberBudgetUpdateResult,
};

pub struct BulkTeamMemberBudgets<'deps> {
    pub teams: &'deps dyn MemberBudgetTeamSource,
    pub access: &'deps TeamAccess,
    pub transactions: &'deps dyn MemberBudgetTransactions,
    pub invalidation: &'deps dyn MemberSpendInvalidation,
    pub audit: &'deps dyn MemberBudgetAudit,
    pub defaults: &'deps dyn TeamBudgetDefaults,
    pub litellm_proxy_admin_name: &'deps str,
    pub litellm_changed_by: Option<&'deps str>,
}

impl BulkTeamMemberBudgets<'_> {
    // ast-grep-ignore: no-long-names
    pub async fn bulk_update_team_member_budgets(
        &self,
        team_id: &str,
        members: &[TeamMemberBudgetPatch],
        auth: &UserAPIKeyAuth,
    ) -> Result<Vec<TeamMemberBudgetUpdateResult>, TeamMemberBudgetError> {
        let caller = TeamCaller::try_from(auth)?;
        let identity = caller_identity(auth)?;
        let team = self.authorized_team(team_id, &caller).await?;
        let mut batch = Batch::plan(team_id, members, &team.fields.base.members_with_roles);
        if batch.applied.is_empty() {
            return Ok(batch.results(&BTreeMap::new(), None));
        }
        batch.default_budget_id = self
            .defaults
            .default_budget_id(team.fields.base.metadata.as_ref());
        let written = self.apply(&batch, &caller).await?;
        self.evict_and_audit(&batch, &written, &identity).await?;
        Ok(batch.results(&written.budgets, written.default_max_budget))
    }

    async fn authorized_team(
        &self,
        team_id: &str,
        caller: &TeamCaller,
    ) -> Result<LiteLLMTeamTable, TeamMemberBudgetError> {
        let Some(team) = self.teams.find_team(team_id).await? else {
            return Err(TeamMemberBudgetError::Problem(team_not_found(team_id)));
        };
        let allowed = self
            .access
            .allows(caller, &team.fields.base, &TEAM_OR_ORG_ADMIN)
            .await?;
        if !allowed {
            return Err(TeamMemberBudgetError::Problem(forbidden(forbidden_detail(
                team_id,
            ))));
        }
        Ok(team)
    }

    async fn apply(
        &self,
        batch: &Batch<'_>,
        caller: &TeamCaller,
    ) -> Result<Written, TeamMemberBudgetError> {
        let mut transaction: Box<dyn MemberBudgetTransaction> = self.transactions.begin().await?;
        let before = transaction
            .memberships(batch.team_id, &batch.user_ids)
            .await?;
        let shared = shared_budget_ids(&*transaction, &before).await?;
        for write in &writes(batch, &before, &shared, caller) {
            transaction.upsert_member(write).await?;
        }
        let after = transaction
            .memberships(batch.team_id, &batch.user_ids)
            .await?;
        let default_max_budget =
            team_default_max_budget(&*transaction, batch.default_budget_id.as_deref()).await?;
        transaction.commit().await?;
        Ok(Written {
            before,
            after,
            budgets: budgets_of(&after),
            default_max_budget,
        })
    }

    async fn evict_and_audit(
        &self,
        batch: &Batch<'_>,
        written: &Written,
        identity: &CallerIdentity,
    ) -> Result<(), TeamMemberBudgetError> {
        for user_id in &batch.user_ids {
            self.invalidation.invalidate(user_id, batch.team_id).await?;
        }
        let before_value = limits_audit_value(&written.before)?;
        let after_value = limits_audit_value(&written.after)?;
        self.audit
            .record(MemberBudgetAuditEntry {
                team_id: batch.team_id,
                litellm_changed_by: self.litellm_changed_by,
                caller: identity,
                litellm_proxy_admin_name: Some(self.litellm_proxy_admin_name),
                before_value: &before_value,
                after_value: &after_value,
            })
            .await;
        Ok(())
    }
}
