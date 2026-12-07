use std::collections::BTreeMap;
use std::convert::Infallible;
use std::sync::Arc;

use async_trait::async_trait;
use betterlite_db::auxiliary_repository::repository::{PrismaClient, TableError};
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::postgres_store::errors::{DbError, is_unique_violation};
use betterlite_db::postgres_store::session::PostgresStore;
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

pub struct PostgresBudgetStore {
    store: Arc<PostgresStore>,
    availability: Availability,
}

impl PostgresBudgetStore {
    #[must_use]
    pub fn new(store: Arc<PostgresStore>) -> Self {
        Self {
            store,
            availability: Availability::default(),
        }
    }

    fn repository(&self) -> BudgetRepository<'_> {
        let client = PrismaClient {
            writer: self.store.as_ref(),
            reader: self.store.as_ref(),
            availability: &self.availability,
        };
        BudgetRepository::new(Some(client))
    }

    async fn write(&self, write: BudgetWrite) -> Result<Option<BudgetRow>, BudgetStoreError> {
        let table = self
            .repository()
            .table()
            .map_err(|error| access_error(&error))?;
        let row = match write {
            BudgetWrite::Create(values) => Some(
                table
                    .create(RowWrite(values))
                    .await
                    .map_err(|error| create_error(&error))?,
            ),
            BudgetWrite::Update { budget_id, values } => table
                .update(RowWrite(values), budget_id)
                .await
                .map_err(|error| table_error(&error))?,
            BudgetWrite::Delete(budget_id) => table
                .delete(budget_id)
                .await
                .map_err(|error| table_error(&error))?,
        };
        row.as_ref().map(decode_value).transpose()
    }

    async fn rows(
        &self,
        sql: &str,
        parameters: &[&(dyn ToSql + Sync)],
    ) -> Result<Vec<BudgetRow>, BudgetStoreError> {
        let client = self
            .store
            .session()
            .await
            .map_err(|error| access_error(&error))?;
        let rows =
            client
                .query(sql, parameters)
                .await
                .map_err(|error| BudgetStoreError::Database {
                    message: error.to_string(),
                })?;
        let mut decoded = Vec::with_capacity(rows.len());
        for row in rows {
            let text: String = row.try_get(0).map_err(|error| BudgetStoreError::Database {
                message: error.to_string(),
            })?;
            decoded.push(decode_row(&text)?);
        }
        Ok(decoded)
    }
}

fn access_error(error: &DbError<Infallible>) -> BudgetStoreError {
    BudgetStoreError::Database {
        message: error.to_string(),
    }
}

fn table_error(error: &TableError) -> BudgetStoreError {
    BudgetStoreError::Database {
        message: error.to_string(),
    }
}

fn create_error(error: &TableError) -> BudgetStoreError {
    if let TableError::Database(database) = error
        && is_unique_violation(database)
    {
        return BudgetStoreError::Duplicate;
    }
    table_error(error)
}

fn decode_row(text: &str) -> Result<BudgetRow, BudgetStoreError> {
    BudgetRow::decode_row(text).map_err(|error| BudgetStoreError::Decode {
        message: error.to_string(),
    })
}

fn decode_value(value: &JsonData) -> Result<BudgetRow, BudgetStoreError> {
    let text = serde_json::to_string(value).map_err(|error| BudgetStoreError::Decode {
        message: error.to_string(),
    })?;
    decode_row(&text)
}

#[async_trait]
impl BudgetStore for PostgresBudgetStore {
    async fn create(
        &self,
        values: BTreeMap<String, JsonData>,
    ) -> Result<BudgetRow, BudgetStoreError> {
        let row = self.write(BudgetWrite::Create(values)).await?;
        row.ok_or_else(|| BudgetStoreError::Database {
            message: String::from("create returned no row"),
        })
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
