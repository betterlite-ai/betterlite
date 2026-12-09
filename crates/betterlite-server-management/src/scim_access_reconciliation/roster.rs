use std::collections::BTreeSet;

use super::membership::error::ScimRosterSyncError;
use super::membership::{RosterWrite, RosterWrites};

mod tests;

// _handle_team_membership_changes: the set differences, every write reported together when the batch raises.
pub async fn handle_team_membership_changes(
    writes: &RosterWrites<'_>,
    user_id: &str,
    existing_teams: &[String],
    new_teams: &[String],
) -> Result<(), ScimRosterSyncError> {
    let existing: BTreeSet<&str> = existing_teams.iter().map(String::as_str).collect();
    let updated: BTreeSet<&str> = new_teams.iter().map(String::as_str).collect();
    let teams_to_add: Vec<String> = updated
        .difference(&existing)
        .map(|team| String::from(*team))
        .collect();
    let teams_to_remove: Vec<String> = existing
        .difference(&updated)
        .map(|team| String::from(*team))
        .collect();
    if teams_to_add.is_empty() && teams_to_remove.is_empty() {
        return Ok(());
    }
    writes
        .patch_team_membership(user_id, &teams_to_add, &teams_to_remove, true)
        .await
}

// _handle_group_membership_changes: sorted member differences, one write per member, and every member attempted before the failures are raised.
pub async fn handle_group_membership_changes(
    writes: &RosterWrites<'_>,
    group_id: &str,
    current_members: &BTreeSet<String>,
    final_members: &BTreeSet<String>,
) -> Result<(), ScimRosterSyncError> {
    let capacity = current_members.len().saturating_add(final_members.len());
    let mut roster_writes = Vec::with_capacity(capacity);
    let team_id = String::from(group_id);
    for member_id in final_members.difference(current_members) {
        roster_writes.push(RosterWrite::Add {
            user_id: member_id.clone(),
            team_id: team_id.clone(),
        });
    }
    for member_id in current_members.difference(final_members) {
        roster_writes.push(RosterWrite::Remove {
            user_id: member_id.clone(),
            team_id: team_id.clone(),
        });
    }
    let failures = writes.run_roster_writes(&roster_writes).await;
    if failures.is_empty() {
        return Ok(());
    }
    Err(ScimRosterSyncError {
        failures,
        attempted: roster_writes.len(),
    })
}
