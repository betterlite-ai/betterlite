use std::collections::BTreeMap;

use async_trait::async_trait;
use betterlite_db::auxiliary_repository::repository::TableError;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_db::postgres_store::errors::is_unique_violation;
use betterlite_db::resource_repository::budget::BudgetRepository;
use betterlite_db::resource_repository::table::RowWrite;
use betterlite_redis::config_sync::table_actions::TableActions as _;
use tokio_postgres::types::ToSql;

use crate::budget_api::row::BudgetRow;
use crate::budget_api::store::{BudgetStore, BudgetStoreError};

const BUDGET_BY_ID_SQL: &str =
    "SELECT row_to_json(t)::text FROM \"LiteLLM_BudgetTable\" AS t WHERE t.\"budget_id\" = $1";
const BUDGET_ALL_SQL: &str = "SELECT row_to_json(t)::text FROM \"LiteLLM_BudgetTable\" AS t";
const BUDGET_MANY_SQL: &str = "SELECT row_to_json(t)::text FROM \"LiteLLM_BudgetTable\" AS t WHERE t.\"budget_id\" = ANY($1::text[])";

enum BudgetWrite {
    Create(BTreeMap<String, JsonData>),
    Update {
        budget_id: String,
        values: BTreeMap<String, JsonData>,
    },
    Delete(String),
}

// BudgetRepository(prisma_client): the budget reads take the replica while it is available, the writes take the writer
pub struct PostgresBudgetStore {
    pub stores: RoutedStores,
}

impl PostgresBudgetStore {
    async fn write(&self, write: BudgetWrite) -> Result<Option<BudgetRow>, BudgetStoreError> {
        let table = BudgetRepository::new(Some(self.stores.client()))
            .table()
            .map_err(BudgetStoreError::Access)?;
        let row = match write {
            BudgetWrite::Create(values) => {
                Some(table.create(RowWrite(values)).await.map_err(create_error)?)
            }
            BudgetWrite::Update { budget_id, values } => table
                .update(RowWrite(values), budget_id)
                .await
                .map_err(BudgetStoreError::Database)?,
            BudgetWrite::Delete(budget_id) => table
                .delete(budget_id)
                .await
                .map_err(BudgetStoreError::Database)?,
        };
        row.as_ref()
            .map(|value| {
                let text = serde_json::to_string(value).map_err(BudgetStoreError::Encode)?;
                BudgetRow::decode_row(&text).map_err(BudgetStoreError::Decode)
            })
            .transpose()
    }

    async fn rows(
        &self,
        sql: &str,
        parameters: &[&(dyn ToSql + Sync)],
    ) -> Result<Vec<BudgetRow>, BudgetStoreError> {
        let client = self
            .stores
            .read_target()
            .session()
            .await
            .map_err(BudgetStoreError::Access)?;
        let rows = client
            .query(sql, parameters)
            .await
            .map_err(BudgetStoreError::Query)?;
        let mut decoded = Vec::with_capacity(rows.len());
        for row in rows {
            let text: String = row.try_get(0).map_err(BudgetStoreError::Query)?;
            decoded.push(BudgetRow::decode_row(&text).map_err(BudgetStoreError::Decode)?);
        }
        Ok(decoded)
    }
}

fn create_error(error: TableError) -> BudgetStoreError {
    if let TableError::Database(database) = &error
        && is_unique_violation(database)
    {
        return BudgetStoreError::Duplicate;
    }
    BudgetStoreError::Database(error)
}

#[async_trait]
impl BudgetStore for PostgresBudgetStore {
    async fn create(
        &self,
        values: BTreeMap<String, JsonData>,
    ) -> Result<BudgetRow, BudgetStoreError> {
        let row = self.write(BudgetWrite::Create(values)).await?;
        row.ok_or(BudgetStoreError::MissingRow)
    }

    async fn update(
        &self,
        budget_id: &str,
        values: BTreeMap<String, JsonData>,
    ) -> Result<Option<BudgetRow>, BudgetStoreError> {
        self.write(BudgetWrite::Update {
            budget_id: budget_id.to_owned(),
            values,
        })
        .await
    }

    async fn find_one(&self, budget_id: &str) -> Result<Option<BudgetRow>, BudgetStoreError> {
        let mut rows = self.rows(BUDGET_BY_ID_SQL, &[&budget_id]).await?;
        Ok(rows.pop())
    }

    async fn find_many(&self, budget_ids: &[String]) -> Result<Vec<BudgetRow>, BudgetStoreError> {
        self.rows(BUDGET_MANY_SQL, &[&budget_ids]).await
    }

    async fn list(&self) -> Result<Vec<BudgetRow>, BudgetStoreError> {
        self.rows(BUDGET_ALL_SQL, &[]).await
    }

    async fn delete(&self, budget_id: &str) -> Result<Option<BudgetRow>, BudgetStoreError> {
        self.write(BudgetWrite::Delete(budget_id.to_owned())).await
    }
}
