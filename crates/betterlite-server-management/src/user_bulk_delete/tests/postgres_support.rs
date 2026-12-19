use async_trait::async_trait;
use betterlite_auth::auth_key_lookup::jwt::{JwtError, JwtMappingSource};
use betterlite_auth::auth_read::jwt_rows::{JwtMappingFilter, JwtMappingRow};
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_postgres_fixture::connection::PostgresFixture;
use betterlite_postgres_fixture::sql::BASELINE;
use clap::Parser;
use deadpool_postgres::{Manager, Pool};
use secrecy::{ExposeSecret as _, SecretString};
use tokio_postgres::types::ToSql;
use tokio_postgres::{Config, NoTls};

// the archive table the transaction writes, so a rollback reads back with no archived row
const DELETED_TOKENS: &str = r#"CREATE TABLE IF NOT EXISTS "LiteLLM_DeletedVerificationToken" (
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

// a named stage makes the batch's user delete raise, so a rollback is read back as the untouched rows
const TRIGGERS: &str = r#"CREATE TABLE IF NOT EXISTS test_failures ("stage" TEXT NOT NULL);
CREATE OR REPLACE FUNCTION test_fail_delete() RETURNS TRIGGER AS $$
BEGIN
    IF EXISTS (SELECT 1 FROM test_failures WHERE "stage" = TG_ARGV[0]) THEN
        RAISE EXCEPTION 'injected failure at %', TG_ARGV[0];
    END IF;
    RETURN OLD;
END;
$$ LANGUAGE plpgsql;
CREATE TRIGGER test_fail_user_delete BEFORE DELETE ON "LiteLLM_UserTable" FOR EACH ROW EXECUTE FUNCTION test_fail_delete('user-delete');"#;

pub(super) const INSERT_TEAM: &str = r#"INSERT INTO "LiteLLM_TeamTable" ("team_id", "members_with_roles", "models") VALUES ($1, to_jsonb($2::TEXT), ARRAY[]::TEXT[])"#;
pub(super) const INSERT_USER: &str =
    r#"INSERT INTO "LiteLLM_UserTable" ("user_id", "user_email", "teams") VALUES ($1, $2, $3)"#;
pub(super) const INSERT_TEAM_MEMBERSHIP: &str =
    r#"INSERT INTO "LiteLLM_TeamMembership" ("user_id", "team_id") VALUES ($1, $2)"#;
pub(super) const INSERT_KEY: &str = r#"INSERT INTO "LiteLLM_VerificationToken" ("token", "user_id", "team_id", "key_name", "models") VALUES ($1, $2, $3, $1, ARRAY[]::TEXT[])"#;
pub(super) const INSERT_INVITATION: &str = r#"INSERT INTO "LiteLLM_InvitationLink" ("id", "user_id", "expires_at", "created_at", "created_by", "updated_at", "updated_by") VALUES ($1, $2, NOW(), NOW(), $2, NOW(), $2)"#;
pub(super) const INSERT_BUDGET: &str = r#"INSERT INTO "LiteLLM_BudgetTable" ("budget_id", "created_by", "updated_by") VALUES ($1, 'seed', 'seed')"#;
pub(super) const INSERT_ORG: &str = r#"INSERT INTO "LiteLLM_OrganizationTable" ("organization_id", "organization_alias", "budget_id", "created_by", "updated_by") VALUES ($1, $1, $1, 'seed', 'seed')"#;
pub(super) const INSERT_ORG_MEMBERSHIP: &str = r#"INSERT INTO "LiteLLM_OrganizationMembership" ("user_id", "organization_id", "user_role") VALUES ($1, $2, $3)"#;
pub(super) const INSERT_FAILURE: &str = r#"INSERT INTO test_failures ("stage") VALUES ($1)"#;
pub(super) const SELECT_ROSTER: &str =
    r#"SELECT ("members_with_roles" #>> '{}') FROM "LiteLLM_TeamTable" WHERE "team_id" = $1"#;
pub(super) const COUNT_USERS: &str = r#"SELECT COUNT(*)::BIGINT FROM "LiteLLM_UserTable""#;
pub(super) const COUNT_KEYS: &str = r#"SELECT COUNT(*)::BIGINT FROM "LiteLLM_VerificationToken""#;
pub(super) const COUNT_ARCHIVED: &str =
    r#"SELECT COUNT(*)::BIGINT FROM "LiteLLM_DeletedVerificationToken""#;
pub(super) const COUNT_INVITATIONS: &str =
    r#"SELECT COUNT(*)::BIGINT FROM "LiteLLM_InvitationLink""#;
pub(super) const COUNT_ORG_MEMBERSHIPS: &str =
    r#"SELECT COUNT(*)::BIGINT FROM "LiteLLM_OrganizationMembership""#;
pub(super) const COUNT_TEAM_MEMBERSHIPS: &str =
    r#"SELECT COUNT(*)::BIGINT FROM "LiteLLM_TeamMembership""#;

#[derive(Parser)]
struct Environment {
    #[arg(long, env = "POSTGRES_TEST_URL")]
    url: Option<String>,
}

pub(super) struct PostgresHarness {
    pub fixture: PostgresFixture,
    pub pool: Pool,
    pub store: PostgresStore,
}

impl PostgresHarness {
    pub(super) async fn open() -> Self {
        let url = Environment::parse_from(["user-bulk-delete-tests"])
            .url
            .map(SecretString::from);
        let mut task = PostgresFixture::provision_with_statements(
            url.as_ref(),
            vec![
                BASELINE.to_owned(),
                DELETED_TOKENS.to_owned(),
                TRIGGERS.to_owned(),
            ],
        );
        let fixture = task.resolve().await.unwrap();
        let config: Config = fixture.options.url.expose_secret().parse().unwrap();
        let pool = Pool::builder(Manager::new(config, NoTls))
            .max_size(6)
            .build()
            .unwrap();
        let store = PostgresStore {
            pool: Some(pool.clone()),
        };
        Self {
            fixture,
            pool,
            store,
        }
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

    pub(super) async fn text(&self, sql: &str, params: &[&(dyn ToSql + Sync)]) -> String {
        let client = self.pool.get().await.unwrap();
        client.query_one(sql, params).await.unwrap().get(0)
    }
}

// the batch's JWT source: every token has one mapping, so the snapshot has one key per token
pub(super) struct StaticJwt;

#[async_trait]
impl JwtMappingSource for StaticJwt {
    async fn find_active_mapping(
        &self,
        _filter: &JwtMappingFilter,
    ) -> Result<Option<JwtMappingRow>, JwtError> {
        Ok(None)
    }

    async fn mappings_for_tokens(
        &self,
        hashed_tokens: &[String],
    ) -> Result<Vec<JwtMappingRow>, JwtError> {
        Ok(hashed_tokens
            .iter()
            .map(|token| JwtMappingRow {
                token: token.clone(),
                jwt_issuer: "https://issuer.example".to_owned(),
                jwt_claim_name: "sub".to_owned(),
                jwt_claim_value: token.clone(),
            })
            .collect())
    }
}
