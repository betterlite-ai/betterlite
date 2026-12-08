use std::collections::BTreeMap;
use std::convert::Infallible;

use async_trait::async_trait;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::postgres_store::errors::{DbError, backend};
use betterlite_db::postgres_store::session::PostgresStore;
use tokio_postgres::Row;

#[derive(Debug, thiserror::Error)]
pub enum ModelTableError {
    #[error("the model table write failed")]
    Storage(#[from] DbError),
    #[error("the model aliases could not be serialized")]
    Aliases(#[from] serde_json::Error),
}

// the four columns _update_model_table writes, the alias map already in its stored JSON-string form
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelAliasWrite {
    pub aliases: String,
    pub created_by: String,
    pub updated_by: String,
}

#[async_trait]
pub trait ModelAliasRows: Send + Sync {
    async fn create_model_alias(&self, write: &ModelAliasWrite) -> Result<i64, ModelTableError>;

    async fn upsert_model_alias(
        &self,
        model_id: i64,
        write: &ModelAliasWrite,
    ) -> Result<i64, ModelTableError>;
}

// _update_model_table: only a dict model_aliases writes, created when the team has no model row and upserted otherwise
pub async fn update_model_table(
    aliases: Option<&BTreeMap<String, JsonData>>,
    model_id: Option<i64>,
    user_id: Option<&str>,
    litellm_proxy_admin_name: &str,
    rows: &dyn ModelAliasRows,
) -> Result<Option<i64>, ModelTableError> {
    let Some(aliases) = aliases else {
        return Ok(model_id);
    };
    let actor = user_id.unwrap_or(litellm_proxy_admin_name);
    let write = ModelAliasWrite {
        aliases: serde_json::to_string(aliases)?,
        created_by: actor.to_owned(),
        updated_by: actor.to_owned(),
    };
    let stored = match model_id {
        Some(id) => rows.upsert_model_alias(id, &write).await?,
        None => rows.create_model_alias(&write).await?,
    };
    Ok(Some(stored))
}

// Prisma stores the JSON string in the Json column, so aliases keeps jsonb_typeof 'string'
const CREATE_SQL: &str = r#"INSERT INTO "LiteLLM_ModelTable" ("aliases", "created_by", "updated_by") VALUES (to_jsonb($1::text), $2, $3) RETURNING "id"::bigint"#;

// upsert's create and update halves carry the same values, and @updatedAt refreshes updated_at
const UPSERT_SQL: &str = r#"INSERT INTO "LiteLLM_ModelTable" ("id", "aliases", "created_by", "updated_by") VALUES ($1, to_jsonb($2::text), $3, $4) ON CONFLICT ("id") DO UPDATE SET "aliases" = EXCLUDED."aliases", "created_by" = EXCLUDED."created_by", "updated_by" = EXCLUDED."updated_by", "updated_at" = CURRENT_TIMESTAMP RETURNING "id"::bigint"#;

pub struct PostgresModelAliasRows<'store> {
    store: &'store PostgresStore,
}

impl<'store> PostgresModelAliasRows<'store> {
    #[must_use]
    pub const fn new(store: &'store PostgresStore) -> Self {
        Self { store }
    }
}

fn stored_id(row: &Row) -> Result<i64, ModelTableError> {
    row.try_get(0)
        .map_err(|driver| ModelTableError::Storage(backend::<Infallible>(driver)))
}

#[async_trait]
impl ModelAliasRows for PostgresModelAliasRows<'_> {
    async fn create_model_alias(&self, write: &ModelAliasWrite) -> Result<i64, ModelTableError> {
        let client = self.store.session().await?;
        let row = client
            .query_one(
                CREATE_SQL,
                &[&write.aliases, &write.created_by, &write.updated_by],
            )
            .await
            .map_err(|driver| ModelTableError::Storage(backend::<Infallible>(driver)))?;
        stored_id(&row)
    }

    async fn upsert_model_alias(
        &self,
        model_id: i64,
        write: &ModelAliasWrite,
    ) -> Result<i64, ModelTableError> {
        let client = self.store.session().await?;
        let row = client
            .query_one(
                UPSERT_SQL,
                &[
                    &model_id,
                    &write.aliases,
                    &write.created_by,
                    &write.updated_by,
                ],
            )
            .await
            .map_err(|driver| ModelTableError::Storage(backend::<Infallible>(driver)))?;
        stored_id(&row)
    }
}
