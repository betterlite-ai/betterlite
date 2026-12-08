use indexmap::IndexMap;

use super::assignments::row_teams;
use super::bounded::bounded;
use super::contracts::{BULK_NEW_USER_CONCURRENCY, PreparedUser, TeamWrite, TeamsData};
use super::error::BulkWriteError;
use super::ports::UserTableActions;

// _detach_failed_teams: users are inserted with their teams already set, so a failed roster write is removed again
pub async fn detach_failed_teams(
    users: &dyn UserTableActions,
    created: &[PreparedUser],
    writes: &IndexMap<String, TeamWrite>,
) -> Result<(), BulkWriteError> {
    let mut updates: Vec<(String, TeamsData)> = Vec::new();
    for user in created {
        let (landed, _) = row_teams(user, writes)?;
        let requested: Vec<String> = user
            .pending
            .teams
            .iter()
            .map(|team| team.team_id.clone())
            .collect();
        if landed != requested {
            updates.push((user.row.user_id.clone(), TeamsData { teams: landed }));
        }
    }
    let outcomes = bounded(
        BULK_NEW_USER_CONCURRENCY,
        updates
            .iter()
            .map(|(user_id, teams)| users.update_teams(user_id, teams))
            .collect(),
    )
    .await;
    for outcome in outcomes {
        if let Err(error) = outcome {
            tracing::warn!(
                error = error.kind(),
                "/user/bulk_new: could not detach failed teams from user"
            );
        }
    }
    Ok(())
}
