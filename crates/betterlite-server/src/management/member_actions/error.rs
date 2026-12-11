use super::problem;
use betterlite_server_management::bulk_team_removal::error::BulkRemovalError;
use betterlite_server_management::list_api::problem::ManagementProblem;
use betterlite_server_management::team_member_budgets::error::TeamMemberBudgetError;

#[derive(Debug, thiserror::Error)]
pub(super) enum ActionError {
    #[error(transparent)]
    Delete(#[from] BulkRemovalError),
    #[error(transparent)]
    Budget(#[from] TeamMemberBudgetError),
    #[error("management dependencies are unavailable")]
    Unavailable,
}

impl ActionError {
    pub(super) fn response(self, detail: &str) -> ManagementProblem {
        match self {
            Self::Delete(BulkRemovalError::Problem(problem))
            | Self::Budget(TeamMemberBudgetError::Problem(problem)) => problem,
            Self::Delete(_) | Self::Budget(_) | Self::Unavailable => {
                tracing::error!("bulk member action failed");
                problem(
                    500,
                    "internal-server-error",
                    "Internal server error",
                    detail,
                )
            }
        }
    }
}
