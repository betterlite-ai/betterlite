use std::collections::BTreeMap;
use std::convert::Infallible;

use async_trait::async_trait;
use betterlite_db::auxiliary_repository::repository::TableError;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::postgres_store::errors::DbError;
use betterlite_db::table_ops::rows::RowError;

use crate::budget_api::row::BudgetRow;

#[derive(Debug, thiserror::Error)]
pub enum BudgetStoreError {
    #[error("the budget id already exists")]
    Duplicate,
    #[error("the budget database could not complete the operation")]
    Database(#[source] TableError),
    #[error("the budget database is not reachable")]
    Access(#[source] DbError<Infallible>),
    #[error("the budget query could not complete")]
    Query(#[source] tokio_postgres::Error),
    #[error("the stored budget row could not be decoded")]
    Decode(#[source] RowError),
    #[error("the stored budget value could not be serialized")]
    Encode(#[source] serde_json::Error),
    #[error("create returned no budget row")]
    MissingRow,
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
