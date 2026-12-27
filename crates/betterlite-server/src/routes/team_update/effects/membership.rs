use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_db::team_rows::member::Member;
use betterlite_server_management::team_update::error::TeamUpdateError;
use betterlite_server_management::team_update::steps::backfill_member_budget_rows;

// B802's backfill after a team member budget write: every member of the roster lands on the budget id.
#[cfg_attr(test, mutants::skip)]
pub(super) async fn backfill_member_budgets(
    team_id: &str,
    roster: &[Member],
    budget_id: &str,
    stores: Option<&RoutedStores>,
) -> Result<(), TeamUpdateError> {
    let Some(database) = stores else {
        return Err(TeamUpdateError::plain("the database is not connected"));
    };
    backfill_member_budget_rows(database, team_id, roster, budget_id).await
}
