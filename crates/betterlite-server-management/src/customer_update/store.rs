use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use betterlite_auth::auth_end_users::rows::END_USER_ONE_SQL;
use betterlite_db::auxiliary_repository::repository::{
    PrismaClient, PrismaTableRepository, TableError,
};
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::identity_rows::end_user::LiteLLMEndUserTable;
use betterlite_db::postgres_store::errors::backend;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::resource_repository::budget::BudgetRepository;
use betterlite_db::resource_repository::table::{ResourceActions, RowWrite};
use betterlite_redis::config_sync::publish::redis_config_change_publisher;
use betterlite_redis::config_sync::table_actions::TableActions as _;
use serde::Deserialize;
use tokio_postgres::types::ToSql;

use crate::customer_create::error::StoreError;
use crate::customer_create::permissions::{DbObjectPermissionUpdates, apply_customer_permission};
use crate::customer_create::rows::CustomerResponse;
use crate::customer_create::store::{CustomerStore, EndUserBinding, PostgresCustomerStore};
use crate::object_permissions::error::ObjectPermissionError;

// find_first with only the budget include: the update helper reads the permission id from the row itself.
const CUSTOMER_WITH_BUDGET_SQL: &str = r#"SELECT (to_jsonb(entry) || jsonb_build_object('litellm_budget_table', CASE WHEN budget."budget_id" IS NULL THEN NULL ELSE to_jsonb(budget) END))::text FROM "LiteLLM_EndUserTable" AS entry LEFT JOIN "LiteLLM_BudgetTable" AS budget ON budget."budget_id" = entry."budget_id" WHERE entry."user_id" = $1"#;
const EXISTING_IDS_SQL: &str = r#"SELECT row_to_json(entry)::text FROM "LiteLLM_EndUserTable" AS entry WHERE entry."user_id" = ANY($1::text[])"#;
const DELETE_CUSTOMERS_SQL: &str =
    r#"DELETE FROM "LiteLLM_EndUserTable" WHERE "user_id" = ANY($1::text[])"#;

// The pre-read row the update partitions against: the budget relation decides create versus update.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExistingCustomer {
    pub budget_id: Option<String>,
    pub object_permission_id: Option<String>,
}

#[derive(Debug, Deserialize)]
struct ExistingId {
    user_id: String,
}

// The writes update_end_user and delete_end_user need, in the order the service makes them.
#[async_trait]
pub trait CustomerUpdateStore: Send + Sync {
    async fn find_customer(&self, user_id: &str) -> Result<Option<ExistingCustomer>, StoreError>;
    async fn apply_object_permission(
        &self,
        non_default_values: &mut BTreeMap<String, JsonData>,
        existing_object_permission_id: Option<&str>,
        customer_data: &mut BTreeMap<String, JsonData>,
    ) -> Result<(), ObjectPermissionError>;
    async fn create_budget(&self, data: BTreeMap<String, JsonData>) -> Result<String, StoreError>;
    async fn update_budget(
        &self,
        budget_id: &str,
        data: BTreeMap<String, JsonData>,
    ) -> Result<(), StoreError>;
    async fn update_customer(
        &self,
        user_id: &str,
        data: BTreeMap<String, JsonData>,
    ) -> Result<Option<()>, StoreError>;
    async fn project_customer(&self, user_id: &str) -> Result<CustomerResponse, StoreError>;
    async fn find_existing_ids(&self, user_ids: &[String]) -> Result<Vec<String>, StoreError>;
    async fn delete_customers(&self, user_ids: &[String]) -> Result<usize, StoreError>;
}

// One Prisma client over the shared writer pool, plus B830's store for the budget insert it already owns.
pub struct PostgresCustomerUpdateStore {
    store: Arc<PostgresStore>,
    availability: Availability,
    customer: PostgresCustomerStore,
}

impl PostgresCustomerUpdateStore {
    #[must_use]
    pub fn new(store: Arc<PostgresStore>) -> Self {
        Self {
            customer: PostgresCustomerStore::new(Arc::clone(&store)),
            store,
            availability: Availability::default(),
        }
    }

    fn prisma(&self) -> PrismaClient<'_> {
        PrismaClient {
            writer: &self.store,
            reader: &self.store,
            availability: &self.availability,
        }
    }
}

#[async_trait]
impl CustomerUpdateStore for PostgresCustomerUpdateStore {
    async fn find_customer(&self, user_id: &str) -> Result<Option<ExistingCustomer>, StoreError> {
        let client = self
            .store
            .session()
            .await
            .map_err(|source| StoreError::Table(TableError::Database(source)))?;
        let fetched = client
            .query_opt(CUSTOMER_WITH_BUDGET_SQL, &[&user_id])
            .await
            .map_err(|source| StoreError::Table(TableError::Database(backend(source))))?;
        let Some(row) = fetched else {
            return Ok(None);
        };
        let text: String = row
            .try_get(0)
            .map_err(|source| StoreError::Table(TableError::Database(backend(source))))?;
        let record: LiteLLMEndUserTable = serde_json::from_str(&text).map_err(StoreError::Row)?;
        let budget_id = record
            .litellm_budget_table
            .and_then(|budget| budget.budget_id);
        Ok(Some(ExistingCustomer {
            budget_id,
            object_permission_id: record.object_permission_id,
        }))
    }

    async fn apply_object_permission(
        &self,
        non_default_values: &mut BTreeMap<String, JsonData>,
        existing_object_permission_id: Option<&str>,
        customer_data: &mut BTreeMap<String, JsonData>,
    ) -> Result<(), ObjectPermissionError> {
        let permissions = DbObjectPermissionUpdates {
            client: Some(self.prisma()),
            registry: &[],
        };
        apply_customer_permission(
            non_default_values,
            existing_object_permission_id,
            customer_data,
            &permissions,
        )
        .await
    }

    async fn create_budget(&self, data: BTreeMap<String, JsonData>) -> Result<String, StoreError> {
        self.customer.create_budget(data).await
    }

    async fn update_budget(
        &self,
        budget_id: &str,
        data: BTreeMap<String, JsonData>,
    ) -> Result<(), StoreError> {
        let repository = BudgetRepository::new(Some(self.prisma()));
        let table = repository.table().map_err(TableError::Database)?;
        let updated = table.update(RowWrite(data), budget_id.to_owned()).await?;
        match updated {
            Some(_row) => Ok(()),
            None => Err(StoreError::MissingRow),
        }
    }

    async fn update_customer(
        &self,
        user_id: &str,
        data: BTreeMap<String, JsonData>,
    ) -> Result<Option<()>, StoreError> {
        let publisher = redis_config_change_publisher(None);
        let repository = PrismaTableRepository::new(Some(self.prisma()), publisher, EndUserBinding);
        let actions = ResourceActions::<EndUserBinding>::new;
        let table = repository
            .table(actions)
            .map_err(|source| StoreError::Table(TableError::Database(source)))?;
        let updated = table.update(RowWrite(data), user_id.to_owned()).await?;
        match updated {
            Some(_row) => Ok(Some(())),
            None => Ok(None),
        }
    }

    async fn project_customer(&self, user_id: &str) -> Result<CustomerResponse, StoreError> {
        include_customer(self.store.as_ref(), user_id).await
    }

    async fn find_existing_ids(&self, user_ids: &[String]) -> Result<Vec<String>, StoreError> {
        let client = self
            .store
            .session()
            .await
            .map_err(|source| StoreError::Table(TableError::Database(source)))?;
        let parameters: [&(dyn ToSql + Sync); 1] = [&user_ids];
        let rows = client
            .query(EXISTING_IDS_SQL, &parameters)
            .await
            .map_err(|source| StoreError::Table(TableError::Database(backend(source))))?;
        let mut existing = Vec::with_capacity(rows.len());
        for row in &rows {
            let text: String = row
                .try_get(0)
                .map_err(|source| StoreError::Table(TableError::Database(backend(source))))?;
            let record: ExistingId = serde_json::from_str(&text).map_err(StoreError::Row)?;
            existing.push(record.user_id);
        }
        Ok(existing)
    }

    async fn delete_customers(&self, user_ids: &[String]) -> Result<usize, StoreError> {
        let client = self
            .store
            .session()
            .await
            .map_err(|source| StoreError::Table(TableError::Database(source)))?;
        let parameters: [&(dyn ToSql + Sync); 1] = [&user_ids];
        let deleted = client
            .execute(DELETE_CUSTOMERS_SQL, &parameters)
            .await
            .map_err(|source| StoreError::Table(TableError::Database(backend(source))))?;
        usize::try_from(deleted)
            .map_err(|source| StoreError::Table(TableError::RowCount { source }))
    }
}

// The update's include read: the row with its budget and permission, exactly as B830's create reads it back.
async fn include_customer(
    store: &PostgresStore,
    user_id: &str,
) -> Result<CustomerResponse, StoreError> {
    let client = store
        .session()
        .await
        .map_err(|source| StoreError::Table(TableError::Database(source)))?;
    let fetched = client
        .query_opt(END_USER_ONE_SQL, &[&user_id])
        .await
        .map_err(|source| StoreError::Table(TableError::Database(backend(source))))?;
    let Some(row) = fetched else {
        return Err(StoreError::MissingRow);
    };
    let text: String = row
        .try_get(0)
        .map_err(|source| StoreError::Table(TableError::Database(backend(source))))?;
    serde_json::from_str(&text).map_err(StoreError::Row)
}
