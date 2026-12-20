use std::sync::Arc;

use betterlite_db::postgres_store::errors::{DbError, backend};
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_prompts::registry::prompt_endpoint_contracts::rows::{
    PromptRow, PromptRowData, PromptRowJson,
};
use betterlite_prompts::registry::prompt_endpoint_contracts::table::{
    PromptColumn, PromptRowFilter, PromptRowOrder, PromptRowQuery, PromptRowUpdate,
    PromptTableActions,
};
use chrono::NaiveDateTime;
use thiserror::Error;
use tokio_postgres::Row;
use tokio_postgres::types::Json;

#[derive(Clone)]
pub(super) struct PromptTable(pub(super) Arc<PostgresStore>);

#[derive(Debug, Error)]
pub(super) enum TableError {
    #[error("the prompt database operation failed")]
    Database(#[from] DbError),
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

const SELECT: &str = r#"SELECT * FROM "LiteLLM_PromptTable"
    WHERE prompt_id = $1 AND ($2::text IS NULL OR environment = $2)
    AND ($3::bigint IS NULL OR version = $3) ORDER BY version DESC LIMIT $4"#;
const ENVIRONMENTS: &str = r#"SELECT DISTINCT ON (environment) * FROM "LiteLLM_PromptTable"
    WHERE prompt_id = $1 AND ($2::text IS NULL OR environment = $2)
    AND ($3::bigint IS NULL OR version = $3) ORDER BY environment, version DESC LIMIT $4"#;
const CREATE: &str = r#"INSERT INTO "LiteLLM_PromptTable"
    (id, prompt_id, version, environment, created_by, litellm_params, prompt_info, created_at, updated_at)
    VALUES (gen_random_uuid()::text, $1, $2::bigint, $3, $4, $5, $6,
            COALESCE($7::timestamptz, now()) AT TIME ZONE 'UTC',
            COALESCE($8::timestamptz, now()) AT TIME ZONE 'UTC') RETURNING *"#;
const UPDATE: &str = r#"UPDATE "LiteLLM_PromptTable"
    SET litellm_params = $2, prompt_info = $3, created_by = COALESCE($4, created_by),
        updated_at = now() AT TIME ZONE 'UTC' WHERE id = $1 RETURNING *"#;
const DELETE: &str = r#"DELETE FROM "LiteLLM_PromptTable"
    WHERE prompt_id = $1 AND ($2::text IS NULL OR environment = $2)"#;

impl PromptTableActions for PromptTable {
    type Failure = TableError;

    async fn find_many(&self, query: PromptRowQuery) -> Result<Vec<PromptRow>, TableError> {
        let filter = query.filter;
        let sql = match (query.order.as_slice(), query.distinct.as_slice()) {
            ([], [PromptColumn::Environment]) => ENVIRONMENTS,
            (
                []
                | [
                    PromptRowOrder {
                        column: PromptColumn::Version,
                        descending: true,
                    },
                ],
                [],
            ) => SELECT,
            _ => return Err(TableError::Query),
        };
        let session = self.0.session().await?;
        let rows = session
            .query(
                sql,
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
            .map_err(TableError::from)
    }

    async fn create(&self, data: PromptRowData) -> Result<PromptRow, TableError> {
        let session = self.0.session().await?;
        let row = session
            .query_one(
                CREATE,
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
        decode(&row).map_err(backend).map_err(TableError::from)
    }

    async fn update(
        &self,
        filter: PromptRowFilter,
        data: PromptRowUpdate,
    ) -> Result<Option<PromptRow>, TableError> {
        let session = self.0.session().await?;
        let row = session
            .query_opt(
                UPDATE,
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
            .map_err(TableError::from)
    }

    async fn delete_many(&self, filter: PromptRowFilter) -> Result<u64, TableError> {
        let session = self.0.session().await?;
        session
            .execute(DELETE, &[&filter.prompt_id, &filter.environment])
            .await
            .map_err(backend)
            .map_err(TableError::from)
    }
}
