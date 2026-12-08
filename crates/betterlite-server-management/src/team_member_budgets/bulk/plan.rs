use std::collections::{BTreeMap, BTreeSet};

use betterlite_db::member_removal_identity::duplicates::duplicate_member_indexes;
use betterlite_db::member_removal_identity::identity::MemberIdentity;
use betterlite_db::team_rows::member::Member;
use betterlite_db::team_rows::membership::LiteLLMTeamMembership;
use betterlite_server_base::key_fields::values::Amount;
use betterlite_server_base::team_access::caller::TeamCaller;

use crate::team_member_budgets::error::TeamMemberBudgetError;
use crate::team_member_budgets::input::MemberBudgetWrite;
use crate::team_member_budgets::ports::MemberBudgetTransaction;
use crate::team_member_budgets::projection::{BudgetLimits, result};
use crate::team_member_budgets::pure::roster_user_id;
use crate::team_request_contracts::bulk_members::{
    TeamMemberBudgetPatch, TeamMemberBudgetUpdateResult,
};

// one request's plan: who it names, which rows repeat, and the sorted ids the writes touch
pub(super) struct Batch<'request> {
    pub(super) team_id: &'request str,
    pub(super) members: &'request [TeamMemberBudgetPatch],
    named: Vec<Option<String>>,
    duplicates: BTreeSet<usize>,
    pub(super) applied: Vec<(usize, String)>,
    pub(super) user_ids: Vec<String>,
    pub(super) default_budget_id: Option<String>,
}

// the memberships on both sides of the write and the limits the response reads back
pub(super) struct Written {
    pub(super) before: Vec<LiteLLMTeamMembership>,
    pub(super) after: Vec<LiteLLMTeamMembership>,
    pub(super) budgets: BTreeMap<String, BudgetLimits>,
    pub(super) default_max_budget: Option<Amount>,
}

impl<'request> Batch<'request> {
    pub(super) fn plan(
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

    pub(super) fn results(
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

pub(super) async fn shared_budget_ids(
    transaction: &dyn MemberBudgetTransaction,
    memberships: &[LiteLLMTeamMembership],
) -> Result<BTreeSet<String>, TeamMemberBudgetError> {
    let budget_ids: BTreeSet<String> = memberships
        .iter()
        .filter_map(|membership| membership.budget_id.clone())
        .collect();
    transaction.shared_budget_ids(&budget_ids).await
}

pub(super) async fn team_default_max_budget(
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

pub(super) fn budgets_of(written: &[LiteLLMTeamMembership]) -> BTreeMap<String, BudgetLimits> {
    written
        .iter()
        .filter_map(|membership| {
            BudgetLimits::from_membership(membership)
                .map(|limits| (membership.user_id.clone(), limits))
        })
        .collect()
}

pub(super) fn writes(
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
