use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use betterlite_auth::auth_end_users::rows::END_USER_ONE_SQL;
use betterlite_db::auxiliary_repository::bindings::EndUserTable as SharedEndUserTable;
use betterlite_db::auxiliary_repository::repository::{
    PrismaClient, PrismaTableRepository, TableBinding, TableError,
};
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::identity_rows::end_user::LiteLLMEndUserTable;
use betterlite_db::postgres_store::errors::backend;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::resource_repository::budget::BudgetRepository;
use betterlite_db::resource_repository::table::{ResourceActions, ResourceBinding, RowWrite};
use betterlite_redis::config_sync::publish::redis_config_change_publisher;
use betterlite_redis::config_sync::table_actions::TableActions;
use betterlite_server_base::key_fields::values::LiteLLMObjectPermissionBase;

use super::error::{CustomerCreateError, StoreError};
use super::rows::{CustomerResponse, blocked_row};
use crate::object_permissions::error::ObjectPermissionError;
use crate::object_permissions::update::set_object_permission;

// The LiteLLM_EndUserTable binding: the shared table list owns its names, and only the key columns are local.
pub struct EndUserBinding;

impl TableBinding for EndUserBinding {
    const NAME: &'static str = <SharedEndUserTable as TableBinding>::NAME;
    const TABLE: &'static str = <SharedEndUserTable as TableBinding>::TABLE;
}

impl ResourceBinding for EndUserBinding {
    const KEY: &'static str = "user_id";
    const ID: Option<&'static str> = Some("user_id");
    const UPDATED_AT: Option<&'static str> = None;
    type Create = RowWrite;
    type Update = RowWrite;
}

// The database work the two write endpoints need: block upserts, budget and customer inserts, and B816.
#[async_trait]
pub trait CustomerStore: Send + Sync {
    async fn upsert_blocked(&self, user_id: &str) -> Result<LiteLLMEndUserTable, StoreError>;
    async fn create_budget(&self, data: BTreeMap<String, JsonData>) -> Result<String, StoreError>;
    async fn create_end_user(
        &self,
        data: BTreeMap<String, JsonData>,
    ) -> Result<CustomerResponse, StoreError>;
    async fn set_object_permission(
        &self,
        data: &mut BTreeMap<String, JsonData>,
    ) -> Result<(), ObjectPermissionError>;
}

// One Prisma client over the shared writer pool; the include read needs a session the pool owns.
pub struct PostgresCustomerStore {
    store: Arc<PostgresStore>,
    availability: Availability,
}

impl PostgresCustomerStore {
    #[must_use]
    pub fn new(store: Arc<PostgresStore>) -> Self {
        Self {
            store,
            availability: Availability::default(),
        }
    }

    // The include read every customer response projects: the row with its budget and its permission.
    pub async fn customer_response(&self, user_id: &str) -> Result<CustomerResponse, StoreError> {
        let client = self
            .store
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

    fn prisma(&self) -> PrismaClient<'_> {
        PrismaClient {
            writer: &self.store,
            reader: &self.store,
            availability: &self.availability,
        }
    }
}

#[async_trait]
impl CustomerStore for PostgresCustomerStore {
    async fn upsert_blocked(&self, user_id: &str) -> Result<LiteLLMEndUserTable, StoreError> {
        let publisher = redis_config_change_publisher(None);
        let repository = PrismaTableRepository::new(Some(self.prisma()), publisher, EndUserBinding);
        let actions = ResourceActions::<EndUserBinding>::new;
        let table = repository
            .table(actions)
            .map_err(|source| StoreError::Table(TableError::Database(source)))?;
        let mut data = BTreeMap::new();
        data.insert("user_id".to_owned(), JsonData::String(user_id.to_owned()));
        data.insert("blocked".to_owned(), JsonData::Bool(true));
        let row = TableActions::upsert(&table, user_id.to_owned(), RowWrite(data)).await?;
        blocked_row(row)
    }

    async fn create_budget(&self, data: BTreeMap<String, JsonData>) -> Result<String, StoreError> {
        let repository = BudgetRepository::new(Some(self.prisma()));
        let table = repository.table().map_err(TableError::Database)?;
        let row = table.create(RowWrite(data)).await?;
        let JsonData::Object(fields) = &row else {
            return Err(StoreError::NotAnObject);
        };
        match fields.get("budget_id") {
            Some(JsonData::String(budget_id)) => Ok(budget_id.clone()),
            Some(
                JsonData::Null
                | JsonData::Bool(_)
                | JsonData::Number(_)
                | JsonData::Array(_)
                | JsonData::Object(_),
            )
            | None => Err(StoreError::MissingColumn { name: "budget_id" }),
        }
    }

    async fn create_end_user(
        &self,
        data: BTreeMap<String, JsonData>,
    ) -> Result<CustomerResponse, StoreError> {
        let publisher = redis_config_change_publisher(None);
        let repository = PrismaTableRepository::new(Some(self.prisma()), publisher, EndUserBinding);
        let actions = ResourceActions::<EndUserBinding>::new;
        let table = repository
            .table(actions)
            .map_err(|source| StoreError::Table(TableError::Database(source)))?;
        let row = TableActions::create(&table, RowWrite(data)).await?;
        let JsonData::Object(fields) = &row else {
            return Err(StoreError::NotAnObject);
        };
        let Some(JsonData::String(user_id)) = fields.get("user_id") else {
            return Err(StoreError::MissingColumn { name: "user_id" });
        };
        self.customer_response(user_id).await
    }

    async fn set_object_permission(
        &self,
        data: &mut BTreeMap<String, JsonData>,
    ) -> Result<(), ObjectPermissionError> {
        set_object_permission(data, Some(self.prisma()), &[]).await
    }
}

// The permission value a customer insert passes to B816: the base's explicit nulls mean "unset".
pub fn permission_value(
    permission: &LiteLLMObjectPermissionBase,
) -> Result<JsonData, CustomerCreateError> {
    let encoded = serde_json::to_value(permission).map_err(CustomerCreateError::Encoding)?;
    let mut data: JsonData =
        serde_json::from_value(encoded).map_err(CustomerCreateError::Encoding)?;
    if let JsonData::Object(fields) = &mut data {
        fields.retain(|_, value| !matches!(value, JsonData::Null));
    }
    Ok(data)
}
