use std::collections::BTreeMap;

use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::key_user_writes::hash::hash_token;
use betterlite_db::migration_ledger::baseline::{PACKAGED_CATALOGS, catalog_statements};
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_postgres_fixture::connection::PostgresFixture;
use clap::Parser;
use deadpool_postgres::{Manager, Pool};
use secrecy::{ExposeSecret as _, SecretString};
use tokio_postgres::NoTls;
use tokio_postgres::types::ToSql;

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

pub(crate) struct SeedUser<'seed> {
    pub(crate) user_id: &'seed str,
    pub(crate) user_alias: Option<&'seed str>,
    pub(crate) spend: f64,
    pub(crate) models: &'seed [&'seed str],
}

pub(crate) struct SeedKey<'seed> {
    pub(crate) token: &'seed str,
    pub(crate) key_alias: Option<&'seed str>,
    pub(crate) budget_id: Option<&'seed str>,
}

pub(crate) struct TestDatabase {
    fixture: PostgresFixture,
    pool: Pool,
    store: PostgresStore,
}

impl TestDatabase {
    pub(crate) async fn start() -> Self {
        let url = Environment::parse_from(["b893-key-persistence-tests"])
            .url
            .map(SecretString::from);
        let mut statements = catalog_statements(&PACKAGED_CATALOGS).expect("the baseline SQL");
        statements.push(SCHEMA.to_owned());
        let fixture = PostgresFixture::provision_with_statements(url.as_ref(), statements)
            .resolve()
            .await
            .expect("the POSTGRES_TEST_URL database");
        let manager = Manager::new(fixture.options.url.expose_secret().parse().unwrap(), NoTls);
        let pool = Pool::builder(manager).max_size(4).build().unwrap();
        Self {
            fixture,
            store: PostgresStore {
                pool: Some(pool.clone()),
            },
            pool,
        }
    }

    pub(crate) const fn store(&self) -> &PostgresStore {
        &self.store
    }

    pub(crate) async fn execute(&self, sql: &str, params: &[&(dyn ToSql + Sync)]) {
        let client = self.pool.get().await.unwrap();
        client.execute(sql, params).await.unwrap();
    }

    pub(crate) async fn seed_user(&self, user: SeedUser<'_>) {
        let models: Vec<String> = user
            .models
            .iter()
            .map(|model| (*model).to_owned())
            .collect();
        self.execute(
            SEED_USER_SQL,
            &[&user.user_id, &user.user_alias, &user.spend, &models],
        )
        .await;
    }

    pub(crate) async fn seed_key(&self, key: SeedKey<'_>) {
        let token = hash_token(key.token);
        self.execute(SEED_KEY_SQL, &[&token, &key.key_alias, &key.budget_id])
            .await;
    }

    pub(crate) async fn seed_budget(&self, budget_id: &str, max_budget: f64) {
        self.execute(SEED_BUDGET_SQL, &[&budget_id, &max_budget])
            .await;
    }

    pub(crate) async fn seed_organization(&self, organization_id: &str, budget_id: &str) {
        self.execute(SEED_ORGANIZATION_SQL, &[&organization_id, &budget_id])
            .await;
    }

    pub(crate) async fn seed_permission(&self, object_permission_id: &str) {
        self.execute(SEED_PERMISSION_SQL, &[&object_permission_id])
            .await;
    }

    pub(crate) async fn user_row(&self, user_id: &str) -> Option<BTreeMap<String, JsonData>> {
        self.row(SELECT_USER_SQL, user_id).await
    }

    pub(crate) async fn key_row(&self, token: &str) -> Option<BTreeMap<String, JsonData>> {
        self.row(SELECT_KEY_SQL, &hash_token(token)).await
    }

    pub(crate) async fn budget_row(&self, budget_id: &str) -> Option<BTreeMap<String, JsonData>> {
        self.row(SELECT_BUDGET_SQL, budget_id).await
    }

    pub(crate) async fn key_count(&self, token: &str) -> i64 {
        let client = self.pool.get().await.unwrap();
        let hashed = hash_token(token);
        client
            .query_one(COUNT_KEY_SQL, &[&hashed])
            .await
            .unwrap()
            .get(0)
    }

    async fn row(&self, sql: &str, id: &str) -> Option<BTreeMap<String, JsonData>> {
        let client = self.pool.get().await.unwrap();
        let row = client.query_opt(sql, &[&id]).await.unwrap()?;
        let text: String = row.get(0);
        let JsonData::Object(fields) = serde_json::from_str(&text).unwrap() else {
            panic!("a stored row is a JSON object");
        };
        Some(fields)
    }

    pub(crate) async fn close(self) {
        self.pool.close();
        self.fixture.close_async().await.unwrap();
    }
}
