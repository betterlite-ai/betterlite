use betterlite_db::identity_rows::key::LiteLLMVerificationToken;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_postgres_fixture::connection::PostgresFixture;
use betterlite_postgres_fixture::sql::BASELINE;
use chrono::NaiveDateTime;
use clap::Parser;
use deadpool_postgres::{Client, Manager, Pool};
use secrecy::{ExposeSecret as _, SecretString};
use tokio_postgres::types::Json;
use tokio_postgres::{NoTls, Row};

const TOKEN_ALTERS: &str = r#"
ALTER TABLE "LiteLLM_VerificationToken" ADD COLUMN IF NOT EXISTS "total_spend" DOUBLE PRECISION NOT NULL DEFAULT 0.0;
ALTER TABLE "LiteLLM_VerificationToken" ADD COLUMN IF NOT EXISTS "agent_id" TEXT;
ALTER TABLE "LiteLLM_VerificationToken" ADD COLUMN IF NOT EXISTS "project_id" TEXT;
ALTER TABLE "LiteLLM_VerificationToken" ADD COLUMN IF NOT EXISTS "tpd_limit" BIGINT;
ALTER TABLE "LiteLLM_VerificationToken" ADD COLUMN IF NOT EXISTS "key_type" TEXT;
ALTER TABLE "LiteLLM_VerificationToken" ADD COLUMN IF NOT EXISTS "policies" TEXT[] DEFAULT ARRAY[]::TEXT[];
ALTER TABLE "LiteLLM_VerificationToken" ADD COLUMN IF NOT EXISTS "access_group_ids" TEXT[] DEFAULT ARRAY[]::TEXT[];
ALTER TABLE "LiteLLM_VerificationToken" ADD COLUMN IF NOT EXISTS "budget_fallbacks" JSONB NOT NULL DEFAULT '{}';
ALTER TABLE "LiteLLM_VerificationToken" ADD COLUMN IF NOT EXISTS "router_settings" JSONB DEFAULT '{}';
ALTER TABLE "LiteLLM_VerificationToken" ADD COLUMN IF NOT EXISTS "object_permission_id" TEXT;
ALTER TABLE "LiteLLM_VerificationToken" ADD COLUMN IF NOT EXISTS "settings_updated_at" TIMESTAMP(3);
ALTER TABLE "LiteLLM_VerificationToken" ADD COLUMN IF NOT EXISTS "last_active" TIMESTAMP(3);
ALTER TABLE "LiteLLM_VerificationToken" ADD COLUMN IF NOT EXISTS "rotation_count" INTEGER DEFAULT 0;
ALTER TABLE "LiteLLM_VerificationToken" ADD COLUMN IF NOT EXISTS "auto_rotate" BOOLEAN DEFAULT false;
ALTER TABLE "LiteLLM_VerificationToken" ADD COLUMN IF NOT EXISTS "rotation_interval" TEXT;
ALTER TABLE "LiteLLM_VerificationToken" ADD COLUMN IF NOT EXISTS "last_rotation_at" TIMESTAMP(3);
ALTER TABLE "LiteLLM_VerificationToken" ADD COLUMN IF NOT EXISTS "key_rotation_at" TIMESTAMP(3);
ALTER TABLE "LiteLLM_VerificationToken" ADD COLUMN IF NOT EXISTS "budget_limits" JSONB;
"#;

const DEPRECATED_TABLE: &str = r#"CREATE TABLE "LiteLLM_DeprecatedVerificationToken" (
    "id" TEXT NOT NULL,
    "token" TEXT NOT NULL,
    "active_token_id" TEXT NOT NULL,
    "revoke_at" TIMESTAMP(3) NOT NULL,
    "created_at" TIMESTAMP(3) NOT NULL DEFAULT CURRENT_TIMESTAMP,
    CONSTRAINT "LiteLLM_DeprecatedVerificationToken_pkey" PRIMARY KEY ("id"),
    CONSTRAINT "LiteLLM_DeprecatedVerificationToken_token_key" UNIQUE ("token")
)"#;

const DELETED_TABLE: &str = r#"CREATE TABLE "LiteLLM_DeletedVerificationToken" (
    "id" TEXT NOT NULL,
    "token" TEXT NOT NULL,
    "key_name" TEXT,
    "key_alias" TEXT,
    "soft_budget_cooldown" BOOLEAN NOT NULL DEFAULT false,
    "spend" DOUBLE PRECISION NOT NULL DEFAULT 0.0,
    "total_spend" DOUBLE PRECISION NOT NULL DEFAULT 0.0,
    "expires" TIMESTAMP(3),
    "models" TEXT[],
    "aliases" JSONB NOT NULL DEFAULT '{}',
    "config" JSONB NOT NULL DEFAULT '{}',
    "user_id" TEXT,
    "team_id" TEXT,
    "agent_id" TEXT,
    "project_id" TEXT,
    "permissions" JSONB NOT NULL DEFAULT '{}',
    "max_parallel_requests" INTEGER,
    "metadata" JSONB NOT NULL DEFAULT '{}',
    "blocked" BOOLEAN,
    "tpm_limit" BIGINT,
    "rpm_limit" BIGINT,
    "tpd_limit" BIGINT,
    "max_budget" DOUBLE PRECISION,
    "budget_duration" TEXT,
    "budget_reset_at" TIMESTAMP(3),
    "allowed_cache_controls" TEXT[] DEFAULT ARRAY[]::TEXT[],
    "allowed_routes" TEXT[] DEFAULT ARRAY[]::TEXT[],
    "key_type" TEXT,
    "policies" TEXT[] DEFAULT ARRAY[]::TEXT[],
    "access_group_ids" TEXT[] DEFAULT ARRAY[]::TEXT[],
    "model_spend" JSONB NOT NULL DEFAULT '{}',
    "model_max_budget" JSONB NOT NULL DEFAULT '{}',
    "budget_fallbacks" JSONB NOT NULL DEFAULT '{}',
    "router_settings" JSONB DEFAULT '{}',
    "budget_id" TEXT,
    "organization_id" TEXT,
    "object_permission_id" TEXT,
    "created_at" TIMESTAMP(3),
    "created_by" TEXT,
    "updated_at" TIMESTAMP(3),
    "updated_by" TEXT,
    "settings_updated_at" TIMESTAMP(3),
    "last_active" TIMESTAMP(3),
    "rotation_count" INTEGER DEFAULT 0,
    "auto_rotate" BOOLEAN DEFAULT false,
    "rotation_interval" TEXT,
    "last_rotation_at" TIMESTAMP(3),
    "key_rotation_at" TIMESTAMP(3),
    "deleted_at" TIMESTAMP(3) NOT NULL DEFAULT CURRENT_TIMESTAMP,
    "deleted_by" TEXT,
    "deleted_by_api_key" TEXT,
    "litellm_changed_by" TEXT,
    CONSTRAINT "LiteLLM_DeletedVerificationToken_pkey" PRIMARY KEY ("id")
)"#;

// the stored key row names org-1, and the verification token's organization FK needs that row
const ORGANIZATION_SEED: &str = r#"
INSERT INTO "LiteLLM_BudgetTable" ("budget_id", "created_by", "updated_by")
    VALUES ('org-1-budget', '', '') ON CONFLICT DO NOTHING;
INSERT INTO "LiteLLM_OrganizationTable" ("organization_id", "organization_alias", "budget_id", "created_by", "updated_by")
    VALUES ('org-1', 'org-1', 'org-1-budget', '', '') ON CONFLICT DO NOTHING;
"#;

const CURRENT_ROW: &str = r#"SELECT "token", "key_name", "settings_updated_at"::text
    FROM "LiteLLM_VerificationToken" WHERE "token" = $1"#;

const CURRENT_UPDATED_AT: &str =
    r#"SELECT "updated_at" FROM "LiteLLM_VerificationToken" WHERE "token" = $1"#;

const DELETED_ROW: &str = r#"SELECT "token", "litellm_changed_by", "deleted_at"
    FROM "LiteLLM_DeletedVerificationToken" WHERE "token" = $1"#;

const DEPRECATED_ROW: &str = r#"SELECT "active_token_id", "revoke_at"
    FROM "LiteLLM_DeprecatedVerificationToken" WHERE "token" = $1"#;

type DeletedRow = (String, Option<String>, NaiveDateTime);

const DEPRECATED_COUNT: &str =
    r#"SELECT COUNT(*) FROM "LiteLLM_DeprecatedVerificationToken" WHERE "token" = $1"#;

const INSERT_TOKEN: &str = r#"INSERT INTO "LiteLLM_VerificationToken"
    ("token", "key_name", "key_alias", "user_id", "team_id", "organization_id", "metadata", "object_permission_id", "access_group_ids")
    VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)"#;

#[derive(Parser)]
struct Environment {
    #[arg(long, env = "POSTGRES_TEST_URL")]
    url: Option<String>,
}

pub(crate) struct TestDatabase {
    pub fixture: PostgresFixture,
    pub pool: Pool,
}

impl TestDatabase {
    pub(crate) async fn start() -> Self {
        let url = Environment::parse_from(["key-rotation-write-tests"])
            .url
            .map(SecretString::from);
        let statements = vec![
            BASELINE.to_owned(),
            TOKEN_ALTERS.to_owned(),
            DEPRECATED_TABLE.to_owned(),
            DELETED_TABLE.to_owned(),
            ORGANIZATION_SEED.to_owned(),
        ];
        let fixture = PostgresFixture::provision_with_statements(url.as_ref(), statements)
            .resolve()
            .await
            .expect("a Postgres database fixture");
        let config = fixture
            .options
            .url
            .expose_secret()
            .parse()
            .expect("the fixture URL parses");
        let pool = Pool::builder(Manager::new(config, NoTls))
            .max_size(4)
            .build()
            .expect("the fixture pool builds");
        Self { fixture, pool }
    }

    #[must_use]
    pub(crate) fn store(&self) -> PostgresStore {
        PostgresStore {
            pool: Some(self.pool.clone()),
        }
    }

    pub(crate) async fn client(&self) -> Client {
        self.pool.get().await.expect("a fixture connection")
    }

    pub(crate) async fn seed(&self, key: &LiteLLMVerificationToken) {
        let token = key
            .token
            .as_ref()
            .map(|token| token.expose_secret().to_owned())
            .expect("the seeded key has a token");
        let metadata =
            Json(serde_json::to_value(&key.metadata).expect("the seeded metadata serializes"));
        self.client()
            .await
            .execute(
                INSERT_TOKEN,
                &[
                    &token,
                    &key.key_name,
                    &key.key_alias,
                    &key.user_id,
                    &key.team_id,
                    &key.org_id,
                    &metadata,
                    &key.object_permission_id,
                    &key.access_group_ids,
                ],
            )
            .await
            .expect("the old key row inserts");
    }

    async fn row(&self, sql: &str, token: &str) -> Option<Row> {
        self.client()
            .await
            .query_opt(sql, &[&token])
            .await
            .expect("the row query runs")
    }

    pub(crate) async fn current_row(
        &self,
        token: &str,
    ) -> Option<(String, Option<String>, Option<String>)> {
        self.row(CURRENT_ROW, token)
            .await
            .map(|row| (row.get(0), row.get(1), row.get(2)))
    }

    pub(crate) async fn updated_at(&self, token: &str) -> Option<NaiveDateTime> {
        self.row(CURRENT_UPDATED_AT, token)
            .await
            .and_then(|row| row.get(0))
    }

    pub(crate) async fn deleted_row(&self, token: &str) -> Option<DeletedRow> {
        self.row(DELETED_ROW, token)
            .await
            .map(|row| (row.get(0), row.get(1), row.get(2)))
    }

    pub(crate) async fn deprecated_row(&self, token: &str) -> Option<(String, NaiveDateTime)> {
        self.row(DEPRECATED_ROW, token)
            .await
            .map(|row| (row.get(0), row.get(1)))
    }

    pub(crate) async fn deprecated_count(&self, token: &str) -> i64 {
        self.client()
            .await
            .query_one(DEPRECATED_COUNT, &[&token])
            .await
            .expect("the overlap count query runs")
            .get(0)
    }

    pub(crate) async fn close(self) {
        self.pool.close();
        self.fixture
            .close_async()
            .await
            .expect("the fixture closes");
    }
}

pub(crate) mod effects;
