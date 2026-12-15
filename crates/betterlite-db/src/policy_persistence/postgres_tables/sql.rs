use std::sync::Arc;

use betterlite_policy::row_adapter::PolicyClause;
use betterlite_redis::config_sync::publish::PublishChange;
use deadpool_postgres::{Client, GenericClient as _};
use serde::de::DeserializeOwned;
use tokio_postgres::Row;
use tokio_postgres::types::ToSql;

use crate::auxiliary_repository::repository::{
    PrismaClient, PrismaTableRepository, TableBinding, TableError,
};
use crate::postgres_store::errors::backend;

use super::clauses::{assignments_clause, filter_clause, update_params};
use super::error::PostgresTableError;

#[derive(Clone)]
pub(super) struct TableStore<'db> {
    pub(super) client: Option<PrismaClient<'db>>,
    pub(super) publish: PublishChange<TableError>,
}

#[derive(Clone, Copy)]
pub(super) enum WriteMode {
    Read,
    IfChanged,
    Always,
}

pub(super) struct UpdateSpec<'spec> {
    table: &'spec str,
    projection: &'spec str,
    filter: &'spec PolicyClause,
    data: &'spec PolicyClause,
}

impl<'spec> UpdateSpec<'spec> {
    #[must_use]
    pub(super) const fn new(
        table: &'spec str,
        projection: &'spec str,
        filter: &'spec PolicyClause,
        data: &'spec PolicyClause,
    ) -> Self {
        Self {
            table,
            projection,
            filter,
            data,
        }
    }
}

#[derive(Clone, Copy)]
pub(super) enum UpdateScope {
    Single,
    Many,
}

impl TableStore<'_> {
    async fn session<B>(&self, binding: B, write: bool) -> Result<Client, PostgresTableError>
    where
        B: TableBinding,
    {
        let repository =
            PrismaTableRepository::new(self.client, Arc::clone(&self.publish), binding);
        let access = repository.access().map_err(TableError::Database)?;
        let store = if write { access.write } else { access.read };
        let client = store.session().await.map_err(TableError::Database)?;
        Ok(client)
    }

    pub(super) async fn rows<B>(
        &self,
        binding: B,
        sql: &str,
        params: &[&(dyn ToSql + Sync)],
        mode: WriteMode,
    ) -> Result<Vec<Row>, PostgresTableError>
    where
        B: TableBinding,
    {
        let client = match mode {
            WriteMode::Read => self.session(binding, false).await?,
            WriteMode::IfChanged | WriteMode::Always => self.session(binding, true).await?,
        };
        let rows = client
            .query(sql, params)
            .await
            .map_err(|source| TableError::Database(backend(source)))?;
        match mode {
            WriteMode::Read => {}
            WriteMode::IfChanged => {
                if !rows.is_empty() {
                    (self.publish)(B::NAME).await?;
                }
            }
            WriteMode::Always => (self.publish)(B::NAME).await?,
        }
        Ok(rows)
    }

    pub(super) async fn one<B, Stored>(
        &self,
        binding: B,
        sql: &str,
        params: &[&(dyn ToSql + Sync)],
        mode: WriteMode,
    ) -> Result<Option<Stored>, PostgresTableError>
    where
        B: TableBinding,
        Stored: DeserializeOwned,
    {
        let rows = self.rows(binding, sql, params, mode).await?;
        let mut decoded = decode_rows::<Stored>(&rows)?;
        Ok(decoded.pop())
    }

    pub(super) async fn update_rows<B>(
        &self,
        binding: B,
        spec: &UpdateSpec<'_>,
        scope: UpdateScope,
    ) -> Result<Vec<Row>, PostgresTableError>
    where
        B: TableBinding,
    {
        let table = spec.table;
        let projection = spec.projection;
        let (where_sql, binds) = filter_clause(spec.filter, 1)?;
        let (returning, mode) = match scope {
            UpdateScope::Single => {
                if where_sql.is_empty() {
                    return Err(PostgresTableError::MissingFilter);
                }
                (format!("({projection})::text"), WriteMode::IfChanged)
            }
            UpdateScope::Many => (String::from("1"), WriteMode::Always),
        };
        let assignments = assignments_clause(spec.data)?;
        let payload = serde_json::to_string(spec.data)
            .map_err(|source| PostgresTableError::Json { source })?;
        let sql = format!(
            r#"UPDATE "{table}" AS t SET {assignments} FROM jsonb_populate_record(NULL::"{table}", $1::text::jsonb) AS r {where_sql} RETURNING {returning}"#
        );
        let params = update_params(&payload, &binds);
        self.rows(binding, &sql, &params, mode).await
    }
}

pub(super) fn decode_rows<Stored>(rows: &[Row]) -> Result<Vec<Stored>, PostgresTableError>
where
    Stored: DeserializeOwned,
{
    let mut decoded: Vec<Stored> = Vec::with_capacity(rows.len());
    for row in rows {
        let text: String = row
            .try_get(0)
            .map_err(|source| TableError::Database(backend(source)))?;
        decoded.push(serde_json::from_str(&text).map_err(TableError::Row)?);
    }
    Ok(decoded)
}
