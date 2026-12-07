use std::sync::Arc;

use betterlite_config::sections::settings::JsonValue;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_postgres_fixture::connection::PostgresFixture;
use clap::Parser;
use deadpool_postgres::{Manager, Pool};
use secrecy::{ExposeSecret as _, SecretString};
use tokio_postgres::NoTls;

// The tables update_end_user and delete_end_user read and write, with the columns their SQL names.
const SCHEMA: &str = r#"
CREATE TABLE "LiteLLM_BudgetTable" (
    budget_id TEXT NOT NULL,
    soft_budget DOUBLE PRECISION,
    max_budget DOUBLE PRECISION,
    max_parallel_requests INTEGER,
    tpm_limit INTEGER,
    rpm_limit INTEGER,
    tpd_limit INTEGER,
    model_max_budget JSONB,
    budget_duration TEXT,
    allowed_models TEXT[],
    temp_budget_increase DOUBLE PRECISION,
    temp_budget_expiry TIMESTAMP,
    budget_reset_at TIMESTAMP,
    created_at TIMESTAMP NOT NULL DEFAULT now(),
    created_by TEXT,
    updated_by TEXT,
    CONSTRAINT "LiteLLM_BudgetTable_pkey" PRIMARY KEY ("budget_id")
);
CREATE TABLE "LiteLLM_ObjectPermissionTable" (
    object_permission_id TEXT NOT NULL,
    mcp_servers TEXT[] DEFAULT ARRAY[]::TEXT[],
    mcp_access_groups TEXT[] DEFAULT ARRAY[]::TEXT[],
    mcp_tool_permissions JSONB,
    vector_stores TEXT[] DEFAULT ARRAY[]::TEXT[],
    agents TEXT[] DEFAULT ARRAY[]::TEXT[],
    agent_access_groups TEXT[] DEFAULT ARRAY[]::TEXT[],
    models TEXT[] DEFAULT ARRAY[]::TEXT[],
    mcp_toolsets TEXT[] DEFAULT ARRAY[]::TEXT[],
    blocked_tools TEXT[] DEFAULT ARRAY[]::TEXT[],
    search_tools TEXT[] DEFAULT ARRAY[]::TEXT[],
    mcp_tool_search_enabled BOOLEAN,
    skills TEXT[] DEFAULT ARRAY[]::TEXT[],
    CONSTRAINT "LiteLLM_ObjectPermissionTable_pkey" PRIMARY KEY ("object_permission_id")
);
CREATE TABLE "LiteLLM_EndUserTable" (
    user_id TEXT NOT NULL,
    blocked BOOLEAN NOT NULL DEFAULT false,
    alias TEXT,
    spend DOUBLE PRECISION DEFAULT 0,
    allowed_model_region TEXT,
    default_model TEXT,
    budget_id TEXT REFERENCES "LiteLLM_BudgetTable" ("budget_id"),
    object_permission_id TEXT REFERENCES "LiteLLM_ObjectPermissionTable" ("object_permission_id"),
    CONSTRAINT "LiteLLM_EndUserTable_pkey" PRIMARY KEY ("user_id")
);
"#;

const INSERT_CUSTOMER_SQL: &str = r#"INSERT INTO "LiteLLM_EndUserTable" ("user_id", "blocked", "alias", "budget_id", "object_permission_id") VALUES ($1, $2, $3, $4, $5)"#;
const INSERT_BUDGET_SQL: &str =
    r#"INSERT INTO "LiteLLM_BudgetTable" ("budget_id", "max_budget") VALUES ($1, $2)"#;
const INSERT_PERMISSION_SQL: &str =
    r#"INSERT INTO "LiteLLM_ObjectPermissionTable" ("object_permission_id") VALUES ($1)"#;
const SELECT_END_USER_SQL: &str =
    r#"SELECT row_to_json(t)::text FROM "LiteLLM_EndUserTable" AS t WHERE t."user_id" = $1"#;
const SELECT_CUSTOMER_BUDGET_SQL: &str =
    r#"SELECT "budget_id" FROM "LiteLLM_EndUserTable" WHERE "user_id" = $1"#;
const SELECT_BUDGET_IDS_SQL: &str =
    r#"SELECT "budget_id" FROM "LiteLLM_BudgetTable" ORDER BY "budget_id""#;
const SELECT_BUDGET_SQL: &str =
    r#"SELECT row_to_json(b)::text FROM "LiteLLM_BudgetTable" AS b WHERE b."budget_id" = $1"#;
const SELECT_BUDGET_ACTOR_SQL: &str =
    r#"SELECT "created_by", "updated_by" FROM "LiteLLM_BudgetTable" WHERE "budget_id" = $1"#;
const SELECT_PERMISSION_SQL: &str = r#"SELECT row_to_json(p)::text FROM "LiteLLM_ObjectPermissionTable" AS p WHERE p."object_permission_id" = $1"#;
const COUNT_PERMISSIONS_SQL: &str =
    r#"SELECT count(*)::bigint FROM "LiteLLM_ObjectPermissionTable""#;
const COUNT_BUDGETS_SQL: &str = r#"SELECT count(*)::bigint FROM "LiteLLM_BudgetTable""#;

#[derive(Parser)]
struct Environment {
    #[arg(long, env = "POSTGRES_TEST_URL")]
    url: Option<String>,
}

pub(crate) struct TestDatabase {
    fixture: PostgresFixture,
    pool: Pool,
    store: Arc<PostgresStore>,
}

impl TestDatabase {
    // A provision failure fails the test: the caller unwraps the fixture like every B860 test does.
    pub(crate) async fn start() -> Self {
        let url = Environment::parse_from(["b831-customer-update-tests"])
            .url
            .map(SecretString::from);
        let fixture =
            PostgresFixture::provision_with_statements(url.as_ref(), vec![SCHEMA.to_owned()])
                .resolve()
                .await
                .unwrap();
        let manager = Manager::new(fixture.options.url.expose_secret().parse().unwrap(), NoTls);
        let pool = Pool::builder(manager).max_size(4).build().unwrap();
        let store = Arc::new(PostgresStore {
            pool: Some(pool.clone()),
        });
        Self {
            fixture,
            pool,
            store,
        }
    }

    pub(crate) fn store(&self) -> Arc<PostgresStore> {
        Arc::clone(&self.store)
    }

    pub(crate) async fn seed_customer(
        &self,
        user_id: &str,
        blocked: bool,
        alias: Option<&str>,
        budget_id: Option<&str>,
        permission_id: Option<&str>,
    ) {
        let client = self.pool.get().await.unwrap();
        client
            .execute(
                INSERT_CUSTOMER_SQL,
                &[&user_id, &blocked, &alias, &budget_id, &permission_id],
            )
            .await
            .unwrap();
    }

    pub(crate) async fn seed_budget(&self, budget_id: &str, max_budget: f64) {
        let client = self.pool.get().await.unwrap();
        client
            .execute(INSERT_BUDGET_SQL, &[&budget_id, &max_budget])
            .await
            .unwrap();
    }

    pub(crate) async fn seed_permission(&self, permission_id: &str) {
        let client = self.pool.get().await.unwrap();
        client
            .execute(INSERT_PERMISSION_SQL, &[&permission_id])
            .await
            .unwrap();
    }

    pub(crate) async fn end_user(&self, user_id: &str) -> Option<JsonValue> {
        let client = self.pool.get().await.unwrap();
        let row = client
            .query_opt(SELECT_END_USER_SQL, &[&user_id])
            .await
            .unwrap()?;
        let text: String = row.get(0);
        Some(serde_json::from_str(&text).unwrap())
    }

    pub(crate) async fn customer_budget(&self, user_id: &str) -> Option<String> {
        let client = self.pool.get().await.unwrap();
        let row = client
            .query_one(SELECT_CUSTOMER_BUDGET_SQL, &[&user_id])
            .await
            .unwrap();
        row.get(0)
    }

    pub(crate) async fn budget_ids(&self) -> Vec<String> {
        let client = self.pool.get().await.unwrap();
        client
            .query(SELECT_BUDGET_IDS_SQL, &[])
            .await
            .unwrap()
            .iter()
            .map(|row| row.get(0))
            .collect()
    }

    pub(crate) async fn budget(&self, budget_id: &str) -> Option<JsonValue> {
        let client = self.pool.get().await.unwrap();
        let row = client
            .query_opt(SELECT_BUDGET_SQL, &[&budget_id])
            .await
            .unwrap()?;
        let text: String = row.get(0);
        Some(serde_json::from_str(&text).unwrap())
    }

    pub(crate) async fn budget_actor(&self, budget_id: &str) -> (String, String) {
        let client = self.pool.get().await.unwrap();
        let row = client
            .query_one(SELECT_BUDGET_ACTOR_SQL, &[&budget_id])
            .await
            .unwrap();
        (row.get(0), row.get(1))
    }

    pub(crate) async fn permission(&self, permission_id: &str) -> Option<JsonValue> {
        let client = self.pool.get().await.unwrap();
        let row = client
            .query_opt(SELECT_PERMISSION_SQL, &[&permission_id])
            .await
            .unwrap()?;
        let text: String = row.get(0);
        Some(serde_json::from_str(&text).unwrap())
    }

    pub(crate) async fn permission_count(&self) -> i64 {
        let client = self.pool.get().await.unwrap();
        let row = client.query_one(COUNT_PERMISSIONS_SQL, &[]).await.unwrap();
        row.get(0)
    }

    pub(crate) async fn budget_count(&self) -> i64 {
        let client = self.pool.get().await.unwrap();
        let row = client.query_one(COUNT_BUDGETS_SQL, &[]).await.unwrap();
        row.get(0)
    }

    pub(crate) async fn close(self) {
        self.pool.close();
        self.fixture.close_async().await.unwrap();
    }
}
