use std::convert::Infallible;
use std::future::Future;

use betterlite_auth::auth_end_users::rows::END_USER_ONE_SQL;
use betterlite_db::postgres_store::diagnostics::DriverError;
use betterlite_db::postgres_store::errors::backend;
use betterlite_db::postgres_store::repository::Repository;
use betterlite_db::postgres_store::rows::{
    FindMany, Key, KeyAction, KeyColumn, Query, RowCodec, Table,
};
use betterlite_db::postgres_store::session::PostgresStore;
use tokio_postgres::Row;

use super::error::{AliasRowError, StoreError};
use super::scope::{CustomerAliasStore, EndUserAliasRow};
use crate::customer_create::rows::CustomerResponse;

// Prisma's find_many(include={litellm_budget_table, object_permission}), the same projection as END_USER_ONE_SQL without its key filter
const END_USER_LIST_SQL: &str = "SELECT (to_jsonb(entry) || jsonb_build_object('litellm_budget_table', CASE WHEN budget.\"budget_id\" IS NULL THEN NULL ELSE to_jsonb(budget) END, 'object_permission', CASE WHEN permission.\"object_permission_id\" IS NULL THEN NULL ELSE to_jsonb(permission) END))::text FROM \"LiteLLM_EndUserTable\" AS entry LEFT JOIN \"LiteLLM_BudgetTable\" AS budget ON budget.\"budget_id\" = entry.\"budget_id\" LEFT JOIN \"LiteLLM_ObjectPermissionTable\" AS permission ON permission.\"object_permission_id\" = entry.\"object_permission_id\"";

const END_USER_ALIAS_ALL_SQL: &str =
    "SELECT to_jsonb(entry)::text FROM \"LiteLLM_EndUserTable\" AS entry";
const END_USER_ALIAS_MEMBERSHIP_SQL: &str = "SELECT to_jsonb(entry)::text FROM \"LiteLLM_EndUserTable\" AS entry WHERE entry.\"user_id\" = ANY($1::text[])";

// The two customer reads of the info and list endpoints; both go through B830's response projection.
pub trait CustomerReadStore: Send + Sync {
    fn find_customer(
        &self,
        end_user_id: &str,
    ) -> impl Future<Output = Result<Option<CustomerResponse>, StoreError>> + Send;

    fn list_customers(
        &self,
    ) -> impl Future<Output = Result<Vec<CustomerResponse>, StoreError>> + Send;
}

// The production adapter over the booted server's writer pool.
pub struct PostgresCustomerReadStore<'db> {
    pub store: &'db PostgresStore,
}

impl<'db> PostgresCustomerReadStore<'db> {
    #[must_use]
    pub const fn new(store: &'db PostgresStore) -> Self {
        Self { store }
    }
}

impl CustomerReadStore for PostgresCustomerReadStore<'_> {
    fn find_customer(
        &self,
        end_user_id: &str,
    ) -> impl Future<Output = Result<Option<CustomerResponse>, StoreError>> + Send {
        customer_row(self.store, end_user_id)
    }

    fn list_customers(
        &self,
    ) -> impl Future<Output = Result<Vec<CustomerResponse>, StoreError>> + Send {
        customer_rows(self.store)
    }
}

impl CustomerAliasStore for PostgresCustomerReadStore<'_> {
    fn end_user_aliases(
        &self,
        end_user_ids: Option<&[String]>,
    ) -> impl Future<Output = Result<Vec<EndUserAliasRow>, StoreError>> + Send {
        alias_rows(self.store, end_user_ids)
    }
}

async fn customer_row(
    store: &PostgresStore,
    end_user_id: &str,
) -> Result<Option<CustomerResponse>, StoreError> {
    let client = store.session().await.map_err(StoreError::Read)?;
    let row = client
        .query_opt(END_USER_ONE_SQL, &[&end_user_id])
        .await
        .map_err(|source| StoreError::Read(backend(source)))?;
    row.as_ref().map(customer_response).transpose()
}

async fn customer_rows(store: &PostgresStore) -> Result<Vec<CustomerResponse>, StoreError> {
    let client = store.session().await.map_err(StoreError::Read)?;
    let rows = client
        .query(END_USER_LIST_SQL, &[])
        .await
        .map_err(|source| StoreError::Read(backend(source)))?;
    rows.iter().map(customer_response).collect()
}

fn customer_response(row: &Row) -> Result<CustomerResponse, StoreError> {
    let stored: String = row
        .try_get(0)
        .map_err(|source| StoreError::Read(backend(source)))?;
    decode_customer_text(&stored)
}

pub(crate) fn decode_customer_text(text: &str) -> Result<CustomerResponse, StoreError> {
    serde_json::from_str(text).map_err(StoreError::Decode)
}

async fn alias_rows(
    store: &PostgresStore,
    end_user_ids: Option<&[String]>,
) -> Result<Vec<EndUserAliasRow>, StoreError> {
    let client = store.session().await.map_err(StoreError::Read)?;
    let repository = Repository {
        client: Some(&client),
        table: EndUserAliasTable,
    };
    match end_user_ids {
        Some(ids) => repository
            .find_many_in(KeyColumn::Id, ids.to_vec())
            .await
            .map_err(StoreError::Aliases),
        None => repository
            .find_many(FindMany::default())
            .await
            .map_err(StoreError::Aliases),
    }
}

// LiteLLM_EndUserTable as B700's find_many_in and find_many read it; scope resolution reaches only those two.
struct EndUserAliasTable;

impl RowCodec for EndUserAliasTable {
    type Model = EndUserAliasRow;
    type Error = AliasRowError;

    fn decode(&self, row: &Row) -> Result<Option<EndUserAliasRow>, AliasRowError> {
        let stored: String = row
            .try_get(0)
            .map_err(|source| AliasRowError::Column(DriverError { driver: source }))?;
        serde_json::from_str(&stored)
            .map(Some)
            .map_err(AliasRowError::Record)
    }
}

impl Table for EndUserAliasTable {
    type Column = Infallible;
    type Filter = Infallible;
    type Order = Infallible;
    type Data = ();

    fn keyed<'query>(
        &'query self,
        _action: KeyAction<'query, ()>,
        _key: Key<'query, Infallible>,
    ) -> Query<'query> {
        Query {
            sql: END_USER_ALIAS_ALL_SQL,
            parameters: Vec::new(),
        }
    }

    fn list<'query>(
        &'query self,
        _options: FindMany<'query, Infallible, Infallible>,
    ) -> Query<'query> {
        Query {
            sql: END_USER_ALIAS_ALL_SQL,
            parameters: Vec::new(),
        }
    }

    fn insert<'query>(&'query self, _data: &'query ()) -> Query<'query> {
        Query {
            sql: END_USER_ALIAS_ALL_SQL,
            parameters: Vec::new(),
        }
    }

    fn count<'query>(&'query self, _filter: Option<&'query [Infallible]>) -> Query<'query> {
        Query {
            sql: END_USER_ALIAS_ALL_SQL,
            parameters: Vec::new(),
        }
    }

    fn membership(&self, _column: KeyColumn<Infallible>) -> &str {
        END_USER_ALIAS_MEMBERSHIP_SQL
    }
}
