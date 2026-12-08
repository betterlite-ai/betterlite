use std::collections::{BTreeMap, BTreeSet};

use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_db::member_removal_identity::duplicates::duplicate_member_indexes;
use betterlite_db::member_removal_identity::identity::MemberIdentity;
use betterlite_db::team_rows::member::Member;
use betterlite_db::team_rows::membership::LiteLLMTeamMembership;
use betterlite_db::team_rows::team::LiteLLMTeamTable;
use betterlite_server_base::audit_events::identity::CallerIdentity;
use betterlite_server_base::key_fields::values::Amount;
use betterlite_server_base::team_access::access::{TEAM_OR_ORG_ADMIN, TeamAccess};
use betterlite_server_base::team_access::caller::TeamCaller;

use super::caller::{caller_identity, forbidden_detail};
use super::error::TeamMemberBudgetError;
use super::input::MemberBudgetWrite;
use super::ports::{
    MemberBudgetAudit, MemberBudgetAuditEntry, MemberBudgetTeamSource, MemberBudgetTransaction,
    MemberBudgetTransactions, MemberSpendInvalidation, TeamBudgetDefaults,
};
use super::projection::{BudgetLimits, limits_audit_value, result};
use super::pure::roster_user_id;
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

// one request's plan: who it names, which rows repeat, and the sorted ids the writes touch
struct Batch<'request> {
    team_id: &'request str,
    members: &'request [TeamMemberBudgetPatch],
    named: Vec<Option<String>>,
    duplicates: BTreeSet<usize>,
    applied: Vec<(usize, String)>,
    user_ids: Vec<String>,
    default_budget_id: Option<String>,
}

// the memberships on both sides of the write and the limits the response reads back
struct Written {
    before: Vec<LiteLLMTeamMembership>,
    after: Vec<LiteLLMTeamMembership>,
    budgets: BTreeMap<String, BudgetLimits>,
    default_max_budget: Option<Amount>,
}

impl<'request> Batch<'request> {
    fn plan(
        team_id: &'request str,
        members: &'request [TeamMemberBudgetPatch],
        roster: &[Member],
    ) -> Self {
        let named = roster_ids(roster, members);
        let duplicates = duplicate_indexes(&named, members);
        let applied = applied_members(&named, &duplicates);
        let mut user_ids: Vec<String> = applied
            .iter()
            .map(|(_index, user_id)| user_id.clone())
            .collect();
        user_ids.sort();
        Self {
            team_id,
            members,
            named,
            duplicates,
            applied,
            user_ids,
            default_budget_id: None,
        }
    }

    fn results(
        &self,
        budgets: &BTreeMap<String, BudgetLimits>,
        default_max_budget: Option<Amount>,
    ) -> Vec<TeamMemberBudgetUpdateResult> {
        self.members
            .iter()
            .enumerate()
            .map(|(index, member)| {
                let resolved = self.named.get(index).and_then(|user_id| user_id.as_deref());
                result(
                    member,
                    resolved,
                    duplicate_error(index, &self.duplicates),
                    budgets,
                    default_max_budget,
                )
            })
            .collect()
    }
}

fn duplicate_error(index: usize, duplicates: &BTreeSet<usize>) -> Option<&'static str> {
    if duplicates.contains(&index) {
        return Some("Duplicate member in request");
    }
    None
}

fn roster_ids(roster: &[Member], members: &[TeamMemberBudgetPatch]) -> Vec<Option<String>> {
    members
        .iter()
        .map(|member| {
            roster_user_id(
                member.reference.user_id.as_deref(),
                member.reference.user_email.as_deref(),
                roster,
            )
        })
        .collect()
}

fn duplicate_indexes(
    named: &[Option<String>],
    members: &[TeamMemberBudgetPatch],
) -> BTreeSet<usize> {
    let identities = requested_identities(members);
    let mut duplicates = duplicate_member_indexes(&identities);
    for (index, user_id) in named.iter().enumerate() {
        let Some(resolved) = user_id else {
            continue;
        };
        if named
            .iter()
            .take(index)
            .flatten()
            .any(|earlier| earlier == resolved)
        {
            duplicates.insert(index);
        }
    }
    duplicates
}

fn requested_identities(members: &[TeamMemberBudgetPatch]) -> Vec<MemberIdentity> {
    members
        .iter()
        .map(|member| MemberIdentity {
            user_id: member.reference.user_id.clone(),
            user_email: member.reference.user_email.clone(),
        })
        .collect()
}

fn applied_members(named: &[Option<String>], duplicates: &BTreeSet<usize>) -> Vec<(usize, String)> {
    named
        .iter()
        .enumerate()
        .filter_map(|(index, user_id)| {
            user_id
                .as_ref()
                .filter(|_named| !duplicates.contains(&index))
                .map(|resolved| (index, resolved.clone()))
        })
        .collect()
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
        let mut transaction = self.transactions.begin().await?;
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

async fn shared_budget_ids(
    transaction: &dyn MemberBudgetTransaction,
    memberships: &[LiteLLMTeamMembership],
) -> Result<BTreeSet<String>, TeamMemberBudgetError> {
    let budget_ids: BTreeSet<String> = memberships
        .iter()
        .filter_map(|membership| membership.budget_id.clone())
        .collect();
    transaction.shared_budget_ids(&budget_ids).await
}

async fn team_default_max_budget(
    transaction: &dyn MemberBudgetTransaction,
    default_budget_id: Option<&str>,
) -> Result<Option<Amount>, TeamMemberBudgetError> {
    let Some(budget_id) = default_budget_id else {
        return Ok(None);
    };
    Ok(transaction
        .find_budget(budget_id)
        .await?
        .and_then(|limits| limits.max_budget))
}

fn budgets_of(written: &[LiteLLMTeamMembership]) -> BTreeMap<String, BudgetLimits> {
    written
        .iter()
        .filter_map(|membership| {
            BudgetLimits::from_membership(membership)
                .map(|limits| (membership.user_id.clone(), limits))
        })
        .collect()
}

fn writes(
    batch: &Batch<'_>,
    before: &[LiteLLMTeamMembership],
    shared: &BTreeSet<String>,
    caller: &TeamCaller,
) -> Vec<MemberBudgetWrite> {
    let actor = caller.user_id.clone().unwrap_or_default();
    let mut planned = Vec::with_capacity(batch.applied.len());
    for (index, user_id) in &batch.applied {
        let Some(patch) = batch.members.get(*index).cloned() else {
            continue;
        };
        planned.push(MemberBudgetWrite {
            team_id: batch.team_id.to_owned(),
            user_id: user_id.clone(),
            existing_budget_id: before
                .iter()
                .find(|membership| &membership.user_id == user_id)
                .and_then(|membership| membership.budget_id.clone()),
            team_default_budget_id: batch.default_budget_id.clone(),
            shared_budget_ids: shared.clone(),
            actor: actor.clone(),
            patch,
        });
    }
    planned
}
