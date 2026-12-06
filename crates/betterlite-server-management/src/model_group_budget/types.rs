use serde::{Deserialize, Serialize};

// DeleteAccessGroupBudgetResponse: budget_deleted is false when the group had no budget row to clear.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeleteAccessGroupBudgetResponse {
    pub access_group: String,
    pub budget_deleted: bool,
    pub message: String,
}
