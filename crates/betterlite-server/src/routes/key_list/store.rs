use std::convert::Infallible;
use std::sync::atomic::Ordering;

use async_trait::async_trait;
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::postgres_store::errors::backend;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_server_management::key_list::aliases::{AliasStore, AliasStoreError};
use betterlite_server_management::key_query_plan::sql::{RenderedQuery, SqlValue};
use tokio_postgres::Row;
use tokio_postgres::types::ToSql;

// the two raw reads key_aliases makes against LiteLLM's verification token table; the oracle cases drive them over HTTP, which nextest never mounts
pub(super) struct PostgresAliasStore<'store> {
    pub writer: &'store PostgresStore,
    pub reader: &'store PostgresStore,
    pub availability: &'store Availability,
}

#[async_trait]
impl AliasStore for PostgresAliasStore<'_> {
    #[cfg_attr(test, mutants::skip)]
    async fn count(&self, query: &RenderedQuery) -> Result<Option<i64>, AliasStoreError> {
        let rows = self.rows(query).await?;
        let Some(row) = rows.first() else {
            return Ok(None);
        };
        let total: i64 = row
            .try_get(0)
            .map_err(|error| AliasStoreError::Database(backend::<Infallible>(error)))?;
        Ok(Some(total))
    }

    #[cfg_attr(test, mutants::skip)]
    async fn aliases(&self, query: &RenderedQuery) -> Result<Vec<String>, AliasStoreError> {
        let rows = self.rows(query).await?;
        rows.iter()
            .map(|row| {
                row.try_get(0)
                    .map_err(|error| AliasStoreError::Database(backend::<Infallible>(error)))
            })
            .collect()
    }
}

impl PostgresAliasStore<'_> {
    #[cfg_attr(test, mutants::skip)]
    async fn rows(&self, query: &RenderedQuery) -> Result<Vec<Row>, AliasStoreError> {
        let store = if self.availability.reader_unavailable.load(Ordering::SeqCst) {
            self.writer
        } else {
            self.reader
        };
        let session = store.session().await.map_err(AliasStoreError::Database)?;
        let params: Vec<&(dyn ToSql + Sync)> = query.params.iter().map(SqlValue::bind).collect();
        session
            .query(query.sql.as_str(), &params)
            .await
            .map_err(|error| AliasStoreError::Database(backend::<Infallible>(error)))
    }
}
