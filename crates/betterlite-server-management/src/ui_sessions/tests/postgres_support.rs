use betterlite_postgres_fixture::connection::PostgresFixture;
use betterlite_postgres_fixture::sql::BASELINE;
use clap::Parser;
use deadpool_postgres::{Manager, Pool};
use secrecy::{ExposeSecret as _, SecretString};
use tokio_postgres::types::ToSql;
use tokio_postgres::{Config, NoTls};

// The two password columns the write touches, added to the baseline user table.
pub(super) const USER_COLUMNS: &str = r#"
ALTER TABLE "LiteLLM_UserTable" ADD COLUMN IF NOT EXISTS "password_reset_required" BOOLEAN DEFAULT false;
ALTER TABLE "LiteLLM_UserTable" ADD COLUMN IF NOT EXISTS "last_breach_check_at" TIMESTAMP(3);
"#;

// The archive table B10129 inserts into, with every column of its insert statement.
pub(super) const DELETED_TOKENS: &str = r#"CREATE TABLE IF NOT EXISTS "LiteLLM_DeletedVerificationToken" (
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

// A named stage makes the archive insert or the session delete raise its recorded message, with the connection-failure SQLSTATE when the stage asks for a transport fault, so each failure stops where revoke_ui_session_keys says it does and B731 can classify it.
pub(super) const FAILURES: &str = r#"CREATE TABLE IF NOT EXISTS test_failures ("stage" TEXT NOT NULL, "message" TEXT NOT NULL, "connection_failure" BOOLEAN NOT NULL DEFAULT false);
CREATE OR REPLACE FUNCTION test_fail() RETURNS TRIGGER AS $$
DECLARE fault RECORD;
BEGIN
    SELECT * INTO fault FROM test_failures WHERE "stage" = TG_ARGV[0];
    IF FOUND THEN
        IF fault."connection_failure" THEN
            RAISE EXCEPTION '%', fault."message" USING ERRCODE = '08006';
        ELSE
            RAISE EXCEPTION '%', fault."message";
        END IF;
    END IF;
    IF TG_OP = 'DELETE' THEN
        RETURN OLD;
    END IF;
    RETURN NEW;
END;
$$ LANGUAGE plpgsql;
CREATE TRIGGER test_fail_archive BEFORE INSERT ON "LiteLLM_DeletedVerificationToken" FOR EACH ROW EXECUTE FUNCTION test_fail('archive');
CREATE TRIGGER test_fail_session_delete BEFORE DELETE ON "LiteLLM_VerificationToken" FOR EACH ROW EXECUTE FUNCTION test_fail('delete');"#;

// The injected failure a stage raises when it only needs the operation to fail, not a particular classification.
pub(super) const INJECTED_FAILURE: &str = "injected failure";

pub(super) const INSERT_USER: &str = r#"INSERT INTO "LiteLLM_UserTable" ("user_id", "password", "password_reset_required", "last_breach_check_at") VALUES ($1, $2, true, NOW())"#;
// tokio-postgres binds &str only as text, so the metadata parameter is typed text and Postgres parses it into jsonb; LiteLLM's Prisma writes models as a list, never null.
pub(super) const INSERT_SESSION: &str = r#"INSERT INTO "LiteLLM_VerificationToken" ("token", "user_id", "team_id", "metadata", "models") VALUES ($1, $2, $3, $4::text::jsonb, ARRAY[]::TEXT[])"#;
pub(super) const INSERT_FAILURE: &str =
    r#"INSERT INTO test_failures ("stage", "message", "connection_failure") VALUES ($1, $2, $3)"#;
pub(super) const CLEAR_FAILURES: &str = "DELETE FROM test_failures";
pub(super) const DELETE_SESSION: &str =
    r#"DELETE FROM "LiteLLM_VerificationToken" WHERE "token" = $1"#;
pub(super) const SELECT_PASSWORD: &str = r#"SELECT COALESCE("password", 'null'), "password_reset_required"::text, COALESCE("last_breach_check_at"::text, 'null') FROM "LiteLLM_UserTable" WHERE "user_id" = $1"#;
pub(super) const SELECT_TOKENS: &str = r#"SELECT COALESCE(string_agg("token", ',' ORDER BY "token"), '') FROM "LiteLLM_VerificationToken""#;
pub(super) const COUNT_ARCHIVED: &str =
    r#"SELECT COUNT(*)::BIGINT FROM "LiteLLM_DeletedVerificationToken""#;
pub(super) const SELECT_ARCHIVED_TOKENS: &str = r#"SELECT COALESCE(string_agg("token", ',' ORDER BY "token"), '') FROM "LiteLLM_DeletedVerificationToken""#;
pub(super) const RENAME_SESSIONS_AWAY: &str =
    r#"ALTER TABLE "LiteLLM_VerificationToken" RENAME TO "LiteLLM_VerificationToken_away""#;
pub(super) const RENAME_SESSIONS_BACK: &str =
    r#"ALTER TABLE "LiteLLM_VerificationToken_away" RENAME TO "LiteLLM_VerificationToken""#;

#[derive(Parser)]
struct Environment {
    #[arg(long, env = "POSTGRES_TEST_URL")]
    url: Option<String>,
}

pub(super) struct PostgresHarness {
    pub fixture: PostgresFixture,
    pub pool: Pool,
}

impl PostgresHarness {
    pub(super) async fn open() -> Self {
        let url = Environment::parse_from(["b789-ui-sessions-tests"])
            .url
            .filter(|url| !url.is_empty())
            .map(SecretString::from);
        let mut task = PostgresFixture::provision_with_statements(
            url.as_ref(),
            vec![
                BASELINE.to_owned(),
                USER_COLUMNS.to_owned(),
                DELETED_TOKENS.to_owned(),
                FAILURES.to_owned(),
            ],
        );
        let fixture = task.resolve().await.unwrap();
        let config: Config = fixture.options.url.expose_secret().parse().unwrap();
        let pool = Pool::builder(Manager::new(config, NoTls))
            .max_size(4)
            .build()
            .unwrap();
        Self { fixture, pool }
    }

    pub(super) async fn close(self) {
        self.pool.close();
        self.fixture.close_async().await.unwrap();
    }

    pub(super) async fn exec(&self, sql: &str, params: &[&(dyn ToSql + Sync)]) {
        let client = self.pool.get().await.unwrap();
        client.execute(sql, params).await.unwrap();
    }

    pub(super) async fn count(&self, sql: &str) -> i64 {
        let client = self.pool.get().await.unwrap();
        client.query_one(sql, &[]).await.unwrap().get(0)
    }

    pub(super) async fn text(&self, sql: &str) -> String {
        let client = self.pool.get().await.unwrap();
        client.query_one(sql, &[]).await.unwrap().get(0)
    }

    pub(super) async fn row(
        &self,
        sql: &str,
        params: &[&(dyn ToSql + Sync)],
    ) -> (String, String, String) {
        let client = self.pool.get().await.unwrap();
        let row = client.query_one(sql, params).await.unwrap();
        (row.get(0), row.get(1), row.get(2))
    }
}
