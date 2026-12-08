use indexmap::IndexMap;

use super::contracts::{PreparedUser, TeamAssignment, TeamWrite};
use super::error::BulkWriteError;

// _assignments_by_team: teams in first-seen request order, members in user then team request order
#[must_use]
pub fn assignments_by_team(created: &[PreparedUser]) -> IndexMap<String, Vec<TeamAssignment>> {
    let mut grouped: IndexMap<String, Vec<TeamAssignment>> = IndexMap::new();
    for user in created {
        for team in &user.pending.teams {
            grouped
                .entry(team.team_id.clone())
                .or_default()
                .push(TeamAssignment {
                    user_id: user.pending.user_id.clone(),
                    user_email: user.row.user_email.clone(),
                    role: team.user_role,
                    max_budget_in_team: team.max_budget_in_team,
                });
        }
    }
    grouped
}

// _row_teams: the requested teams the user landed in and the failure text for the ones they did not
pub fn row_teams(
    prepared: &PreparedUser,
    writes: &IndexMap<String, TeamWrite>,
) -> Result<(Vec<String>, Vec<String>), BulkWriteError> {
    let mut landed = Vec::new();
    let mut failures = Vec::new();
    for team in &prepared.pending.teams {
        let Some(write) = writes.get(&team.team_id) else {
            return Err(BulkWriteError::Store {
                message: format!("no team write for {}", team.team_id),
            });
        };
        if write.added.contains(&prepared.row.user_id) {
            landed.push(team.team_id.clone());
        }
        if let Some(reason) = write.failed.get(&prepared.row.user_id) {
            failures.push(reason.clone());
        }
    }
    Ok((landed, failures))
}
