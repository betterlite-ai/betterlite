use std::collections::BTreeSet;

use betterlite_db::team_rows::membership::LiteLLMTeamMembership;

use super::error::TeamMemberBudgetError;
use super::input::RosterMember;
use super::ports::TeamMembershipBackfill;
use crate::team_fields::rows::{LogValue, sanitize_for_log};

// the two info lines, with the team and budget ids stripped of CR and LF first
#[must_use]
pub fn backfilled_message(created: usize, team_id: &str, budget_id: &str) -> String {
    format!(
        "Backfilled {created} team_memberships for team {} with budget {}",
        sanitize_for_log(LogValue::Display(team_id)),
        sanitize_for_log(LogValue::Display(budget_id))
    )
}

#[must_use]
pub fn populated_message(healed: u64, team_id: &str, budget_id: &str) -> String {
    format!(
        "Populated budget_id on {healed} existing team_memberships for team {} with budget {}",
        sanitize_for_log(LogValue::Display(team_id)),
        sanitize_for_log(LogValue::Display(budget_id))
    )
}

fn missing_user_ids(
    existing: &[LiteLLMTeamMembership],
    members_with_roles: &[RosterMember<'_>],
) -> Vec<String> {
    let existing_ids: BTreeSet<&str> = existing
        .iter()
        .map(|membership| membership.user_id.as_str())
        .collect();
    members_with_roles
        .iter()
        .filter_map(RosterMember::user_id)
        .filter(|user_id| !existing_ids.contains(*user_id))
        .map(str::to_owned)
        .collect()
}

// the populated message is logged only when rows changed
pub(crate) const fn should_log_populated(healed: u64) -> bool {
    healed > 0
}

// ast-grep-ignore: no-long-names
pub async fn backfill_team_member_budget_entries(
    backfill: &dyn TeamMembershipBackfill,
    team_id: &str,
    members_with_roles: &[RosterMember<'_>],
    budget_id: &str,
) -> Result<(), TeamMemberBudgetError> {
    if members_with_roles.is_empty() {
        return Ok(());
    }
    let existing = backfill.memberships(team_id).await?;
    let missing = missing_user_ids(&existing, members_with_roles);
    if !missing.is_empty() {
        backfill
            .create_missing(team_id, &missing, budget_id)
            .await?;
        let message = backfilled_message(missing.len(), team_id, budget_id);
        tracing::info!("{message}");
    }
    let healed = backfill.heal_nulls(team_id, budget_id).await?;
    if should_log_populated(healed) {
        let message = populated_message(healed, team_id, budget_id);
        tracing::info!("{message}");
    }
    Ok(())
}
