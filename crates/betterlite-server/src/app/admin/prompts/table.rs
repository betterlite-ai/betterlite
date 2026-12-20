use std::future::{Future, ready};
use std::num::TryFromIntError;
use std::sync::Arc;

use betterlite_db::auxiliary_repository::bindings::PromptTable;
use betterlite_db::auxiliary_repository::repository::{
    PrismaClient, PrismaTableRepository, TableAccess, TableBinding as _, TableError,
};
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::postgres_store::errors::{DbError, backend};
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_prompts::registry::prompt_endpoint_contracts::rows::{
    PromptRow, PromptRowData, PromptRowJson,
};
use betterlite_prompts::registry::prompt_endpoint_contracts::table::{
    PromptColumn, PromptRowFilter, PromptRowOrder, PromptRowQuery, PromptRowUpdate,
    PromptTableActions,
};
use betterlite_redis::config_sync::publish::PublishChange;
use betterlite_redis::config_sync::table_actions::{ConfigSyncTableActions, TableActions};
use chrono::NaiveDateTime;
use thiserror::Error;
use tokio_postgres::Row;
use tokio_postgres::types::Json;

#[derive(Clone)]
pub(super) struct PromptStore {
    pub(super) db: Arc<PostgresStore>,
    pub(super) availability: Arc<Availability>,
    pub(super) publish: PublishChange<TableError>,
}

struct Actions<'db> {
    access: TableAccess<'db>,
}

impl PromptStore {
    fn table(&self) -> Result<ConfigSyncTableActions<Actions<'_>>, DbError> {
        let client = PrismaClient {
            reader: &self.db,
            writer: &self.db,
            availability: &self.availability,
        };
        let repository =
            PrismaTableRepository::new(Some(client), Arc::clone(&self.publish), PromptTable);
        repository.table(|access| Actions { access })
    }
}

#[derive(Debug, Error)]
pub(super) enum StoreError {
    #[error("the prompt database operation failed")]
    Database(#[from] DbError),
    #[error("the prompt table operation failed")]
    Table(#[from] TableError),
    #[error("the deleted prompt count did not fit in u64")]
    Count(#[from] TryFromIntError),
    #[error("unsupported prompt table query")]
    Query,
}

fn decode(row: &Row) -> Result<PromptRow, tokio_postgres::Error> {
    let params: Json<PromptRowJson> = row.try_get("litellm_params")?;
    let info: Option<Json<PromptRowJson>> = row.try_get("prompt_info")?;
    Ok(PromptRow {
        id: row.try_get("id")?,
        prompt_id: row.try_get("prompt_id")?,
        version: i64::from(row.try_get::<_, i32>("version")?),
        environment: row.try_get("environment")?,
        created_by: row.try_get("created_by")?,
        created_at: row.try_get::<_, NaiveDateTime>("created_at")?.and_utc(),
        updated_at: row.try_get::<_, NaiveDateTime>("updated_at")?.and_utc(),
        litellm_params: params.0,
        prompt_info: info.map(|value| value.0),
    })
}

const FILTER: &str = "WHERE prompt_id = $1 AND ($2::text IS NULL OR environment = $2)
    AND ($3::bigint IS NULL OR version = $3)";

fn select_sql(query: &PromptRowQuery) -> Result<String, StoreError> {
    let table = PromptTable::TABLE;
    match (query.order.as_slice(), query.distinct.as_slice()) {
        ([], [PromptColumn::Environment]) => Ok(format!(
            r#"SELECT DISTINCT ON (environment) * FROM "{table}" {FILTER}
            ORDER BY environment, version DESC LIMIT $4"#
        )),
        (
            []
            | [
                PromptRowOrder {
                    column: PromptColumn::Version,
                    descending: true,
                },
            ],
            [],
        ) => Ok(format!(
            r#"SELECT * FROM "{table}" {FILTER} ORDER BY version DESC LIMIT $4"#
        )),
        _ => Err(StoreError::Query),
    }
}

impl PromptTableActions for PromptStore {
    type Failure = StoreError;

    async fn find_many(&self, query: PromptRowQuery) -> Result<Vec<PromptRow>, StoreError> {
        let sql = select_sql(&query)?;
        let filter = query.filter;
        let table = self.table()?;
        let session = table.as_ref().access.read.session().await?;
        let rows = session
            .query(
                &sql,
                &[
                    &filter.prompt_id,
                    &filter.environment,
                    &filter.version,
                    &query.take,
                ],
            )
            .await
            .map_err(backend)?;
        rows.iter()
            .map(decode)
            .collect::<Result<_, _>>()
            .map_err(backend)
            .map_err(StoreError::from)
    }

    async fn create(&self, data: PromptRowData) -> Result<PromptRow, StoreError> {
        self.table()?.create(data).await.map_err(StoreError::Table)
    }

    async fn update(
        &self,
        filter: PromptRowFilter,
        data: PromptRowUpdate,
    ) -> Result<Option<PromptRow>, StoreError> {
        self.table()?
            .update(data, filter)
            .await
            .map_err(StoreError::Table)
    }

    async fn delete_many(&self, filter: PromptRowFilter) -> Result<u64, StoreError> {
        let count = self.table()?.delete_many(filter).await?;
        u64::try_from(count).map_err(StoreError::Count)
    }
}

impl TableActions for Actions<'_> {
    type Row = PromptRow;
    type Filter = PromptRowFilter;
    type CreateData = PromptRowData;
    type UpdateData = PromptRowUpdate;
    type Failure = TableError;

    async fn create(&self, data: PromptRowData) -> Result<PromptRow, TableError> {
        let sql = format!(
            r#"INSERT INTO "{}"
            (id, prompt_id, version, environment, created_by, litellm_params, prompt_info, created_at, updated_at)
            VALUES (gen_random_uuid()::text, $1, $2::bigint, $3, $4, $5, $6,
                    COALESCE($7::timestamptz, now()) AT TIME ZONE 'UTC',
                    COALESCE($8::timestamptz, now()) AT TIME ZONE 'UTC') RETURNING *"#,
            PromptTable::TABLE
        );
        let session = self.access.write.session().await?;
        let row = session
            .query_one(
                &sql,
                &[
                    &data.prompt_id,
                    &data.version,
                    &data.environment,
                    &data.created_by,
                    &data.litellm_params.map(Json),
                    &data.prompt_info.map(Json),
                    &data.created_at,
                    &data.updated_at,
                ],
            )
            .await
            .map_err(backend)?;
        decode(&row).map_err(backend).map_err(TableError::Database)
    }

    async fn update(
        &self,
        data: PromptRowUpdate,
        filter: PromptRowFilter,
    ) -> Result<Option<PromptRow>, TableError> {
        let sql = format!(
            r#"UPDATE "{}"
            SET litellm_params = $2, prompt_info = $3, created_by = COALESCE($4, created_by),
                updated_at = now() AT TIME ZONE 'UTC' WHERE id = $1 RETURNING *"#,
            PromptTable::TABLE
        );
        let session = self.access.write.session().await?;
        let row = session
            .query_opt(
                &sql,
                &[
                    &filter.id,
                    &Json(data.litellm_params),
                    &Json(data.prompt_info),
                    &data.created_by,
                ],
            )
            .await
            .map_err(backend)?;
        row.as_ref()
            .map(decode)
            .transpose()
            .map_err(backend)
            .map_err(TableError::Database)
    }

    async fn delete_many(&self, filter: PromptRowFilter) -> Result<usize, TableError> {
        let sql = format!(
            r#"DELETE FROM "{}"
            WHERE prompt_id = $1 AND ($2::text IS NULL OR environment = $2)"#,
            PromptTable::TABLE
        );
        let session = self.access.write.session().await?;
        let count = session
            .execute(&sql, &[&filter.prompt_id, &filter.environment])
            .await
            .map_err(backend)?;
        usize::try_from(count).map_err(|source| TableError::RowCount { source })
    }

    // Only the three writes in PromptTableActions are valid for this private adapter.
    fn create_many(
        &self,
        _data: Vec<PromptRowData>,
    ) -> impl Future<Output = Result<usize, TableError>> + Send {
        ready(Err(TableError::MissingRow))
    }

    fn update_many(
        &self,
        _data: PromptRowUpdate,
        _filter: PromptRowFilter,
    ) -> impl Future<Output = Result<usize, TableError>> + Send {
        ready(Err(TableError::MissingRow))
    }

    fn upsert(
        &self,
        _filter: PromptRowFilter,
        _data: PromptRowData,
    ) -> impl Future<Output = Result<PromptRow, TableError>> + Send {
        ready(Err(TableError::MissingRow))
    }

    fn delete(
        &self,
        _filter: PromptRowFilter,
    ) -> impl Future<Output = Result<Option<PromptRow>, TableError>> + Send {
        ready(Err(TableError::MissingRow))
    }
}
