use std::collections::BTreeSet;

use super::error::AccessGroupReadError;
use super::protocols::records::TeamRecord;
use super::protocols::tables::{TeamTable, TeamWhere};

// B822's write precondition: one lookup on the caller's transaction, then a 400 listing every unknown id once
pub async fn require_teams_exist<Table>(
    team_table: &Table,
    team_ids: &[String],
) -> Result<(), AccessGroupReadError>
where
    Table: TeamTable + ?Sized,
{
    if team_ids.is_empty() {
        return Ok(());
    }
    let found: Vec<TeamRecord> = team_table
        .find_many(&TeamWhere::IdIn(team_ids.to_vec()))
        .await?;
    let known: BTreeSet<&str> = found.iter().map(|team| team.team_id.as_str()).collect();
    let mut missing = BTreeSet::new();
    for team_id in team_ids {
        if !known.contains(team_id.as_str()) {
            missing.insert(team_id.as_str());
        }
    }
    if missing.is_empty() {
        return Ok(());
    }
    Err(AccessGroupReadError::UnknownTeams {
        team_ids: missing.into_iter().collect::<Vec<&str>>().join(", "),
    })
}
