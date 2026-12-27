use std::collections::BTreeMap;

use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::key_user_writes::hash::hash_token;
use betterlite_db::migration_ledger::baseline::{PACKAGED_CATALOGS, catalog_statements};
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_postgres_fixture::connection::PostgresFixture;
use clap::Parser;
use deadpool_postgres::{Manager, Pool};
use secrecy::{ExposeSecret as _, SecretString};
use tokio_postgres::types::ToSql;
use tokio_postgres::{Config, NoTls};

use super::FixtureError;

// The columns the baseline migration predates, plus one check per table that a test trips on purpose.
const SCHEMA: &str = r#"
ALTER TABLE "LiteLLM_VerificationToken"
    ADD COLUMN IF NOT EXISTS "total_spend" DOUBLE PRECISION NOT NULL DEFAULT 0.0,
    ADD COLUMN IF NOT EXISTS "router_settings" JSONB,
    ADD COLUMN IF NOT EXISTS "agent_id" TEXT,
    ADD COLUMN IF NOT EXISTS "project_id" TEXT,
    ADD COLUMN IF NOT EXISTS "tpd_limit" BIGINT,
    ADD COLUMN IF NOT EXISTS "allowed_routes" TEXT[] DEFAULT ARRAY[]::TEXT[],
    ADD COLUMN IF NOT EXISTS "key_type" TEXT,
    ADD COLUMN IF NOT EXISTS "policies" TEXT[] DEFAULT ARRAY[]::TEXT[],
    ADD COLUMN IF NOT EXISTS "access_group_ids" TEXT[] DEFAULT ARRAY[]::TEXT[],
    ADD COLUMN IF NOT EXISTS "budget_fallbacks" JSONB NOT NULL DEFAULT '{}',
    ADD COLUMN IF NOT EXISTS "object_permission_id" TEXT,
    ADD COLUMN IF NOT EXISTS "settings_updated_at" TIMESTAMP(3),
    ADD COLUMN IF NOT EXISTS "last_active" TIMESTAMP(3),
    ADD COLUMN IF NOT EXISTS "auto_rotate" BOOLEAN DEFAULT false,
    ADD COLUMN IF NOT EXISTS "rotation_interval" TEXT,
    ADD COLUMN IF NOT EXISTS "key_rotation_at" TIMESTAMP(3),
    ADD COLUMN IF NOT EXISTS "budget_limits" JSONB;
ALTER TABLE "LiteLLM_UserTable"
    ADD COLUMN IF NOT EXISTS "object_permission_id" TEXT,
    ADD COLUMN IF NOT EXISTS "password_reset_required" BOOLEAN,
    ADD COLUMN IF NOT EXISTS "last_breach_check_at" TIMESTAMP(3),
    ADD COLUMN IF NOT EXISTS "policies" TEXT[] DEFAULT ARRAY[]::TEXT[];
CREATE TABLE IF NOT EXISTS "LiteLLM_ObjectPermissionTable" (
    "object_permission_id" TEXT NOT NULL,
    CONSTRAINT "LiteLLM_ObjectPermissionTable_pkey" PRIMARY KEY ("object_permission_id")
);
ALTER TABLE "LiteLLM_UserTable" ADD CONSTRAINT "B893_UserTable_reject"
    CHECK ("user_id" IS DISTINCT FROM 'reject-user');
ALTER TABLE "LiteLLM_VerificationToken" ADD CONSTRAINT "B893_Token_reject"
    CHECK ("key_alias" IS DISTINCT FROM 'reject-key');
"#;

const SEED_USER_SQL: &str = r#"INSERT INTO "LiteLLM_UserTable"
    (user_id, user_alias, spend, models) VALUES ($1, $2, $3, $4)"#;
const SEED_KEY_SQL: &str = r#"INSERT INTO "LiteLLM_VerificationToken"
    (token, key_alias, budget_id, metadata) VALUES ($1, $2, $3, '{}'::jsonb)"#;
const SEED_BUDGET_SQL: &str = r#"INSERT INTO "LiteLLM_BudgetTable"
    (budget_id, max_budget, created_by, updated_by) VALUES ($1, $2, 'seed', 'seed')"#;
const SEED_ORGANIZATION_SQL: &str = r#"INSERT INTO "LiteLLM_OrganizationTable"
    (organization_id, organization_alias, budget_id, created_by, updated_by)
    VALUES ($1, $1, $2, 'seed', 'seed')"#;
const SEED_PERMISSION_SQL: &str =
    r#"INSERT INTO "LiteLLM_ObjectPermissionTable" (object_permission_id) VALUES ($1)"#;
const SELECT_USER_SQL: &str =
    r#"SELECT row_to_json(t)::text FROM "LiteLLM_UserTable" AS t WHERE t."user_id" = $1"#;
const SELECT_KEY_SQL: &str =
    r#"SELECT row_to_json(t)::text FROM "LiteLLM_VerificationToken" AS t WHERE t."token" = $1"#;
const SELECT_BUDGET_SQL: &str =
    r#"SELECT row_to_json(t)::text FROM "LiteLLM_BudgetTable" AS t WHERE t."budget_id" = $1"#;
const COUNT_KEY_SQL: &str =
    r#"SELECT count(*)::bigint FROM "LiteLLM_VerificationToken" AS t WHERE t."token" = $1"#;

#[derive(Parser)]
struct Environment {
    #[arg(long, env = "POSTGRES_TEST_URL")]
    url: Option<String>,
}

pub struct SeedUser<'seed> {
    pub user_id: &'seed str,
    pub user_alias: Option<&'seed str>,
    pub spend: f64,
    pub models: &'seed [&'seed str],
}

pub struct SeedKey<'seed> {
    pub token: &'seed str,
    pub key_alias: Option<&'seed str>,
    pub budget_id: Option<&'seed str>,
}

pub struct TestDatabase {
    fixture: PostgresFixture,
    pool: Pool,
    store: PostgresStore,
}

impl TestDatabase {
    pub async fn start() -> Result<Self, FixtureError> {
        let url = Environment::parse_from(["b893-key-persistence-tests"])
            .url
            .map(SecretString::from);
        let mut statements = catalog_statements(&PACKAGED_CATALOGS)?;
        statements.push(SCHEMA.to_owned());
        let fixture = PostgresFixture::provision_with_statements(url.as_ref(), statements)
            .resolve()
            .await?;
        let config = fixture.options.url.expose_secret().parse::<Config>()?;
        let pool = Pool::builder(Manager::new(config, NoTls))
            .max_size(4)
            .build()?;
        Ok(Self {
            fixture,
            store: PostgresStore {
                pool: Some(pool.clone()),
            },
            pool,
        })
    }

    #[must_use]
    pub const fn store(&self) -> &PostgresStore {
        &self.store
    }

    pub async fn execute(
        &self,
        sql: &str,
        params: &[&(dyn ToSql + Sync)],
    ) -> Result<(), FixtureError> {
        let client = self.pool.get().await?;
        client.execute(sql, params).await?;
        Ok(())
    }

    pub async fn seed_user(&self, user: SeedUser<'_>) -> Result<(), FixtureError> {
        let models: Vec<String> = user
            .models
            .iter()
            .map(|model| (*model).to_owned())
            .collect();
        self.execute(
            SEED_USER_SQL,
            &[&user.user_id, &user.user_alias, &user.spend, &models],
        )
        .await
    }

    pub async fn seed_key(&self, key: SeedKey<'_>) -> Result<(), FixtureError> {
        let token = hash_token(key.token);
        self.execute(SEED_KEY_SQL, &[&token, &key.key_alias, &key.budget_id])
            .await
    }

    pub async fn seed_budget(&self, budget_id: &str, max_budget: f64) -> Result<(), FixtureError> {
        self.execute(SEED_BUDGET_SQL, &[&budget_id, &max_budget])
            .await
    }

    pub async fn seed_organization(
        &self,
        organization_id: &str,
        budget_id: &str,
    ) -> Result<(), FixtureError> {
        self.execute(SEED_ORGANIZATION_SQL, &[&organization_id, &budget_id])
            .await
    }

    pub async fn seed_permission(&self, object_permission_id: &str) -> Result<(), FixtureError> {
        self.execute(SEED_PERMISSION_SQL, &[&object_permission_id])
            .await
    }

    pub async fn user_row(
        &self,
        user_id: &str,
    ) -> Result<Option<BTreeMap<String, JsonData>>, FixtureError> {
        self.row(SELECT_USER_SQL, user_id).await
    }

    pub async fn key_row(
        &self,
        token: &str,
    ) -> Result<Option<BTreeMap<String, JsonData>>, FixtureError> {
        self.row(SELECT_KEY_SQL, &hash_token(token)).await
    }

    pub async fn budget_row(
        &self,
        budget_id: &str,
    ) -> Result<Option<BTreeMap<String, JsonData>>, FixtureError> {
        self.row(SELECT_BUDGET_SQL, budget_id).await
    }

    pub async fn key_count(&self, token: &str) -> Result<i64, FixtureError> {
        let client = self.pool.get().await?;
        let hashed = hash_token(token);
        let row = client.query_one(COUNT_KEY_SQL, &[&hashed]).await?;
        Ok(row.try_get(0)?)
    }

    async fn row(
        &self,
        sql: &str,
        id: &str,
    ) -> Result<Option<BTreeMap<String, JsonData>>, FixtureError> {
        let client = self.pool.get().await?;
        let Some(row) = client.query_opt(sql, &[&id]).await? else {
            return Ok(None);
        };
        let text: String = row.try_get(0)?;
        match serde_json::from_str(&text)? {
            JsonData::Object(fields) => Ok(Some(fields)),
            JsonData::Null
            | JsonData::Bool(_)
            | JsonData::Number(_)
            | JsonData::String(_)
            | JsonData::Array(_) => Err(FixtureError::NotAnObject),
        }
    }

    pub async fn close(self) -> Result<(), FixtureError> {
        self.pool.close();
        Ok(self.fixture.close_async().await?)
    }
}
