use std::collections::BTreeMap;

use async_trait::async_trait;
use betterlite_db::budget_permission_rows::JsonData;

use crate::member_budget_patch::error::MemberBudgetError;
use crate::member_budget_patch::record::BudgetRecord;

// _PrismaBudgetTable: the budget actions the member helpers issue, and _PrismaBudgetRecord the row they read.
#[async_trait]
pub trait BudgetTable: Send + Sync {
    async fn find_unique(&self, budget_id: &str)
    -> Result<Option<BudgetRecord>, MemberBudgetError>;

    async fn create(
        &self,
        data: BTreeMap<String, JsonData>,
    ) -> Result<BudgetRecord, MemberBudgetError>;

    async fn update(
        &self,
        budget_id: &str,
        data: BTreeMap<String, JsonData>,
    ) -> Result<(), MemberBudgetError>;
}

// B1227's member write transaction structurally supplies the same budget actions plus the membership link.
#[async_trait]
pub trait BudgetWriteTx: BudgetTable {
    async fn disconnect_membership(
        &self,
        user_id: &str,
        team_id: &str,
    ) -> Result<(), MemberBudgetError>;

    async fn connect_membership(
        &self,
        user_id: &str,
        team_id: &str,
        budget_id: &str,
    ) -> Result<(), MemberBudgetError>;
}

// _budget_table: the caller's transaction when it has one, the repository otherwise.
#[must_use]
pub fn budget_table<'a>(
    repository: &'a dyn BudgetTable,
    session: Option<&'a dyn BudgetWriteTx>,
) -> &'a dyn BudgetTable {
    match session {
        Some(session) => session,
        None => repository,
    }
}
