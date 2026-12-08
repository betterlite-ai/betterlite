use std::collections::{BTreeMap, BTreeSet};

use betterlite_db::team_rows::member::{Member, MemberBase, MemberRole};
use betterlite_db::team_rows::team::LiteLLMTeamTable;

use super::contracts::{MembershipData, RosterData, TeamAssignment, TeamWrite};
use super::error::BulkWriteError;
use super::payload::default_member_budget_id;
use super::ports::{MemberBudgetResolver, NewMemberBudget, RosterTransaction, TeamRosterSession};
use crate::proxy_request_contracts::user::TeamUserRole;

// _write_team_roster: a team write that failed is reported on its rows, never raised out of the batch
pub async fn write_team(
    session: &dyn TeamRosterSession,
    team: &LiteLLMTeamTable,
    members: &[TeamAssignment],
    budgets: &dyn MemberBudgetResolver,
) -> TeamWrite {
    match session.write_team(team, members, budgets).await {
        Ok(write) => write,
        Err(error) => team_failure(team, members, &error),
    }
}

fn team_failure(
    team: &LiteLLMTeamTable,
    members: &[TeamAssignment],
    error: &BulkWriteError,
) -> TeamWrite {
    tracing::error!(
        members = members.len(),
        "/user/bulk_new: failed to add members to a team"
    );
    let team_id = team.fields.base.team_id.clone();
    let message = format!("Failed to add user to team {team_id}: {error}");
    TeamWrite {
        team_id,
        after: Vec::new(),
        added: BTreeSet::new(),
        failed: members
            .iter()
            .map(|member| (member.user_id.clone(), message.clone()))
            .collect(),
    }
}

// everything _write_team_roster does inside prisma_client.tx(), in source order: the lock, the locked read, the budgets, the memberships, the rewrite
pub async fn team_transaction(
    transaction: &dyn RosterTransaction,
    team: &LiteLLMTeamTable,
    members: &[TeamAssignment],
    budgets: &dyn MemberBudgetResolver,
) -> Result<TeamWrite, BulkWriteError> {
    let team_id = team.fields.base.team_id.clone();
    transaction.lock_team(&team_id).await?;
    let roster =
        transaction
            .locked_roster(&team_id)
            .await?
            .ok_or_else(|| BulkWriteError::TeamNotFound {
                team_id: team_id.clone(),
            })?;
    let new_members = members_to_add(&roster, members);
    let budget_ids = resolve_budgets(transaction, team, &new_members, budgets).await?;
    let rows = membership_rows(&team_id, &new_members, budget_ids);
    transaction.insert_memberships(&rows).await?;
    let after = rewrite_merged_roster(transaction, &team_id, &roster, &new_members).await?;
    Ok(TeamWrite {
        team_id,
        after,
        added: members
            .iter()
            .map(|member| member.user_id.clone())
            .collect(),
        failed: BTreeMap::new(),
    })
}

// the submitted members whose user id is not already in the locked roster, in request order
fn members_to_add<'members>(
    roster: &[Member],
    members: &'members [TeamAssignment],
) -> Vec<&'members TeamAssignment> {
    let present: BTreeSet<&str> = roster
        .iter()
        .filter_map(|member| member.base.user_id.as_deref())
        .collect();
    members
        .iter()
        .filter(|member| !present.contains(member.user_id.as_str()))
        .collect()
}

fn membership_rows(
    team_id: &str,
    new_members: &[&TeamAssignment],
    budget_ids: Vec<Option<String>>,
) -> Vec<MembershipData> {
    new_members
        .iter()
        .zip(budget_ids)
        .map(|(member, budget_id)| MembershipData {
            team_id: team_id.to_owned(),
            user_id: member.user_id.clone(),
            budget_id,
        })
        .collect()
}

// the locked roster plus the new members, written back before it is returned
async fn rewrite_merged_roster(
    transaction: &dyn RosterTransaction,
    team_id: &str,
    roster: &[Member],
    new_members: &[&TeamAssignment],
) -> Result<Vec<Member>, BulkWriteError> {
    let after: Vec<Member> = roster
        .iter()
        .cloned()
        .chain(new_members.iter().map(|member| roster_member(member)))
        .collect();
    let rendered = RosterData {
        members_with_roles: serde_json::to_string(&after).map_err(|error| {
            BulkWriteError::Payload {
                message: error.to_string(),
            }
        })?,
    };
    transaction.rewrite_roster(team_id, &rendered).await?;
    Ok(after)
}

// _resolve_member_budget_id calls run one at a time, with the team default models and the metadata budget id
async fn resolve_budgets(
    transaction: &dyn RosterTransaction,
    team: &LiteLLMTeamTable,
    new_members: &[&TeamAssignment],
    budgets: &dyn MemberBudgetResolver,
) -> Result<Vec<Option<String>>, BulkWriteError> {
    let allowed_models = team
        .fields
        .base
        .default_team_member_models
        .as_deref()
        .filter(|models| !models.is_empty());
    let default_budget_id = default_member_budget_id(team.fields.base.metadata.as_ref());
    let mut ids = Vec::with_capacity(new_members.len());
    for member in new_members {
        let request = NewMemberBudget {
            max_budget_in_team: member.max_budget_in_team,
            allowed_models,
            budget_duration: None,
            default_team_budget_id: default_budget_id.as_deref(),
        };
        ids.push(budgets.resolve(transaction, &request).await?);
    }
    Ok(ids)
}

fn roster_member(assignment: &TeamAssignment) -> Member {
    Member {
        base: MemberBase {
            user_id: Some(assignment.user_id.clone()),
            user_email: assignment.user_email.clone(),
        },
        role: member_role(assignment.role),
    }
}

const fn member_role(role: TeamUserRole) -> MemberRole {
    match role {
        TeamUserRole::User => MemberRole::User,
        TeamUserRole::Admin => MemberRole::Admin,
    }
}
