use std::collections::BTreeSet;
use std::convert::Infallible;
use std::slice::from_ref;

use async_trait::async_trait;
use betterlite_db::postgres_store::errors::backend;
use betterlite_db::postgres_store::session::PostgresStore;

use super::super::contracts::{TeamsData, UserCreateData};
use super::super::error::BulkWriteError;
use super::super::ports::UserTableActions;
use super::fault_error;

// the JSON columns travel as their serialized text and land as jsonb strings, the way Prisma stores a str
const INSERT_USERS_SQL: &str = r#"INSERT INTO "LiteLLM_UserTable" ("user_id", "user_email", "user_alias", "user_role", "team_id", "max_budget", "spend", "models", "metadata", "max_parallel_requests", "tpm_limit", "rpm_limit", "budget_duration", "budget_reset_at", "allowed_cache_controls", "sso_user_id", "object_permission_id", "teams", "model_max_budget") SELECT src."user_id", src."user_email", src."user_alias", src."user_role", src."team_id", src."max_budget", src."spend", src."models", to_jsonb(src."metadata"), src."max_parallel_requests", src."tpm_limit", src."rpm_limit", src."budget_duration", src."budget_reset_at"::TIMESTAMPTZ AT TIME ZONE 'UTC', src."allowed_cache_controls", src."sso_user_id", src."object_permission_id", src."teams", to_jsonb(src."model_max_budget") FROM jsonb_to_recordset($1::jsonb) AS src("user_id" TEXT, "user_email" TEXT, "user_alias" TEXT, "user_role" TEXT, "team_id" TEXT, "max_budget" DOUBLE PRECISION, "spend" DOUBLE PRECISION, "models" TEXT[], "metadata" TEXT, "max_parallel_requests" INTEGER, "tpm_limit" BIGINT, "rpm_limit" BIGINT, "budget_duration" TEXT, "budget_reset_at" TEXT, "allowed_cache_controls" TEXT[], "sso_user_id" TEXT, "object_permission_id" TEXT, "teams" TEXT[], "model_max_budget" TEXT)"#;
const FIND_IDS_SQL: &str =
    r#"SELECT "user_id" FROM "LiteLLM_UserTable" WHERE "user_id" = ANY($1::TEXT[])"#;
const WRITE_TEAMS_SQL: &str = r#"UPDATE "LiteLLM_UserTable" SET "teams" = $2::TEXT[], "updated_at" = (NOW() AT TIME ZONE 'UTC') WHERE "user_id" = $1"#;

pub struct PostgresUserTable {
    pub store: PostgresStore,
}

#[async_trait]
impl UserTableActions for PostgresUserTable {
    async fn create_many(&self, payloads: &[UserCreateData]) -> Result<(), BulkWriteError> {
        let client = self
            .store
            .session()
            .await
            .map_err(|error| fault_error(&error))?;
        let json = serde_json::to_string(payloads).map_err(|error| BulkWriteError::Payload {
            message: error.to_string(),
        })?;
        client
            .execute(INSERT_USERS_SQL, &[&json])
            .await
            .map_err(|source| fault_error(&backend::<Infallible>(source)))?;
        Ok(())
    }

    async fn create(&self, payload: &UserCreateData) -> Result<(), BulkWriteError> {
        let rows = from_ref(payload);
        self.create_many(rows).await
    }

    async fn find_user_ids(&self, user_ids: &[String]) -> Result<BTreeSet<String>, BulkWriteError> {
        let client = self
            .store
            .session()
            .await
            .map_err(|error| fault_error(&error))?;
        let rows = client
            .query(FIND_IDS_SQL, &[&user_ids])
            .await
            .map_err(|source| fault_error(&backend::<Infallible>(source)))?;
        let mut found = BTreeSet::new();
        for row in &rows {
            let user_id: String = row
                .try_get(0)
                .map_err(|source| fault_error(&backend::<Infallible>(source)))?;
            found.insert(user_id);
        }
        Ok(found)
    }

    async fn update_teams(&self, user_id: &str, teams: &TeamsData) -> Result<(), BulkWriteError> {
        let client = self
            .store
            .session()
            .await
            .map_err(|error| fault_error(&error))?;
        client
            .execute(WRITE_TEAMS_SQL, &[&user_id, &teams.teams])
            .await
            .map_err(|source| fault_error(&backend::<Infallible>(source)))?;
        Ok(())
    }
}
