use std::collections::BTreeMap;

use async_trait::async_trait;
use betterlite_db::budget_permission_rows::JsonData;

use crate::budget_api::row::BudgetRow;

#[derive(Debug, thiserror::Error)]
pub enum BudgetStoreError {
    #[error("the budget id already exists")]
    Duplicate,
    #[error("the stored budget row could not be decoded: {message}")]
    Decode { message: String },
    #[error("the budget database could not complete the operation: {message}")]
    Database { message: String },
}

// The BudgetRepository table actions and the queries the six routes need, behind one seam for tests.
#[async_trait]
pub trait BudgetStore: Send + Sync {
    async fn create(
        &self,
        values: BTreeMap<String, JsonData>,
    ) -> Result<BudgetRow, BudgetStoreError>;

    async fn update(
        &self,
        budget_id: &str,
        values: BTreeMap<String, JsonData>,
    ) -> Result<Option<BudgetRow>, BudgetStoreError>;

    async fn find_one(&self, budget_id: &str) -> Result<Option<BudgetRow>, BudgetStoreError>;

    async fn find_many(&self, budget_ids: &[String]) -> Result<Vec<BudgetRow>, BudgetStoreError>;

    async fn list(&self) -> Result<Vec<BudgetRow>, BudgetStoreError>;

    async fn delete(&self, budget_id: &str) -> Result<Option<BudgetRow>, BudgetStoreError>;
}
