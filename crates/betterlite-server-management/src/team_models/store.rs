use async_trait::async_trait;
use betterlite_db::postgres_store::errors::{DbError, backend};
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::team_repository::decoder::{TeamRecord, TeamRecordError};
use chrono::{DateTime, Utc};
use tokio_postgres::Client;
use tokio_postgres::types::ToSql;

// LiteLLM's execute_raw statement verbatim: a null or empty models list starts from the
// all-proxy-models sentinel, and DISTINCT dedupes the concatenated grants inside one UPDATE.
const APPEND_SQL: &str = r#"UPDATE "LiteLLM_TeamTable"
SET models = (
  SELECT ARRAY(SELECT DISTINCT unnest(
    CASE WHEN cardinality(COALESCE(models, ARRAY[]::text[])) = 0
         THEN ARRAY['all-proxy-models']::text[]
         ELSE models
    END || $1::text[]
  ))
)
WHERE team_id = $2"#;
const TOUCH_SQL: &str =
    r#"UPDATE "LiteLLM_TeamTable" SET updated_at = $2::text::timestamp WHERE team_id = $1"#;
const WRITE_MODELS_SQL: &str = r#"UPDATE "LiteLLM_TeamTable"
    SET models = $2::text[], updated_at = $3::text::timestamp
    WHERE team_id = $1"#;
// The update Prisma runs re-reads the row with the relations the auth path caches; a null
// list column arrives empty, as in model_info_scope.
const REREAD_SQL: &str = r#"SELECT (to_jsonb(found) || jsonb_build_object(
    'admins', COALESCE(to_jsonb(found.admins), '[]'::jsonb),
    'members', COALESCE(to_jsonb(found.members), '[]'::jsonb),
    'models', COALESCE(to_jsonb(found.models), '[]'::jsonb)
))::TEXT FROM (
    SELECT t.*,
        (SELECT to_jsonb(m.*) FROM "LiteLLM_ModelTable" AS m WHERE m."id" = t."model_id") AS litellm_model_table,
        (SELECT to_jsonb(p.*) FROM "LiteLLM_ObjectPermissionTable" AS p WHERE p."object_permission_id" = t."object_permission_id") AS object_permission
    FROM "LiteLLM_TeamTable" AS t WHERE t."team_id" = $1
) found"#;

#[derive(Debug, thiserror::Error)]
pub enum TeamModelStoreError {
    #[error(transparent)]
    Database(#[from] DbError),
    #[error(transparent)]
    Record(#[from] TeamRecordError),
}

// The row operations team model mutation needs; LiteLLM reaches them through Prisma's client.
#[async_trait]
pub trait TeamModelStore: Send + Sync {
    async fn find_team(&self, team_id: &str) -> Result<Option<TeamRecord>, TeamModelStoreError>;

    async fn append_models(
        &self,
        team_id: &str,
        models: &[String],
    ) -> Result<(), TeamModelStoreError>;

    async fn write_updated_at(
        &self,
        team_id: &str,
        now: DateTime<Utc>,
    ) -> Result<Option<TeamRecord>, TeamModelStoreError>;

    async fn write_models(
        &self,
        team_id: &str,
        models: &[String],
        now: DateTime<Utc>,
    ) -> Result<Option<TeamRecord>, TeamModelStoreError>;
}

pub struct PostgresTeamModels<'database> {
    pub store: &'database PostgresStore,
}

#[async_trait]
impl TeamModelStore for PostgresTeamModels<'_> {
    async fn find_team(&self, team_id: &str) -> Result<Option<TeamRecord>, TeamModelStoreError> {
        let client = self.store.session().await?;
        read_reread(&client, team_id).await
    }

    async fn append_models(
        &self,
        team_id: &str,
        models: &[String],
    ) -> Result<(), TeamModelStoreError> {
        let client = self.store.session().await?;
        let parameters: [&(dyn ToSql + Sync); 2] = [&models, &team_id];
        client
            .execute(APPEND_SQL, &parameters)
            .await
            .map_err(backend)?;
        Ok(())
    }

    async fn write_updated_at(
        &self,
        team_id: &str,
        now: DateTime<Utc>,
    ) -> Result<Option<TeamRecord>, TeamModelStoreError> {
        let client = self.store.session().await?;
        let stamp = timestamp_text(now);
        let parameters: [&(dyn ToSql + Sync); 2] = [&team_id, &stamp];
        let written = client
            .execute(TOUCH_SQL, &parameters)
            .await
            .map_err(backend)?;
        if written == 0_u64 {
            return Ok(None);
        }
        read_reread(&client, team_id).await
    }

    async fn write_models(
        &self,
        team_id: &str,
        models: &[String],
        now: DateTime<Utc>,
    ) -> Result<Option<TeamRecord>, TeamModelStoreError> {
        let client = self.store.session().await?;
        let stamp = timestamp_text(now);
        let parameters: [&(dyn ToSql + Sync); 3] = [&team_id, &models, &stamp];
        let written = client
            .execute(WRITE_MODELS_SQL, &parameters)
            .await
            .map_err(backend)?;
        if written == 0_u64 {
            return Ok(None);
        }
        read_reread(&client, team_id).await
    }
}

async fn read_reread(
    client: &Client,
    team_id: &str,
) -> Result<Option<TeamRecord>, TeamModelStoreError> {
    let parameters: [&(dyn ToSql + Sync); 1] = [&team_id];
    let found = client
        .query_opt(REREAD_SQL, &parameters)
        .await
        .map_err(backend)?;
    let Some(row) = found else {
        return Ok(None);
    };
    let stored: String = row.try_get(0).map_err(backend)?;
    Ok(TeamRecord::parse(stored.as_bytes())?)
}

fn timestamp_text(now: DateTime<Utc>) -> String {
    now.naive_utc().format("%Y-%m-%dT%H:%M:%S%.f").to_string()
}
