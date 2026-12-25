use std::sync::Arc;

use axum::response::IntoResponse as _;
use betterlite_db::postgres_store::errors::backend;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_postgres_fixture::connection::PostgresFixture;
use clap::Parser;
use deadpool_postgres::{Manager, Pool};
use secrecy::{ExposeSecret as _, SecretString};
use tokio_postgres::NoTls;
use tokio_postgres::types::ToSql;

use crate::organization_read::error::OrganizationReadError;
use crate::organization_read::query::{OrganizationQuery, OrganizationScope};
use crate::organization_read::read::OrganizationReadStore as _;
use crate::organization_read::store::PostgresOrganizationStore;

// Every column the read SQL projects, with the defaults the proxy schema gives them.
const SCHEMA: &str = r#"
CREATE TABLE "LiteLLM_BudgetTable" (
    budget_id TEXT NOT NULL,
    soft_budget DOUBLE PRECISION,
    max_budget DOUBLE PRECISION,
    max_parallel_requests BIGINT,
    tpm_limit BIGINT,
    rpm_limit BIGINT,
    tpd_limit BIGINT,
    model_max_budget JSONB,
    budget_duration TEXT,
    allowed_models TEXT[] DEFAULT ARRAY[]::TEXT[],
    temp_budget_increase DOUBLE PRECISION,
    temp_budget_expiry TIMESTAMP,
    created_by TEXT,
    updated_by TEXT,
    budget_reset_at TIMESTAMP,
    created_at TIMESTAMP NOT NULL DEFAULT CURRENT_TIMESTAMP,
    updated_at TIMESTAMP NOT NULL DEFAULT CURRENT_TIMESTAMP,
    CONSTRAINT "LiteLLM_BudgetTable_pkey" PRIMARY KEY (budget_id)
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
    CONSTRAINT "LiteLLM_ObjectPermissionTable_pkey" PRIMARY KEY (object_permission_id)
);
CREATE TABLE "LiteLLM_OrganizationTable" (
    organization_id TEXT NOT NULL,
    organization_alias TEXT NOT NULL,
    budget_id TEXT NOT NULL REFERENCES "LiteLLM_BudgetTable"(budget_id),
    spend DOUBLE PRECISION NOT NULL DEFAULT 0.0,
    metadata JSONB DEFAULT '{}'::jsonb,
    models TEXT[] DEFAULT ARRAY[]::TEXT[],
    model_spend JSONB DEFAULT '{}'::jsonb,
    created_by TEXT NOT NULL,
    updated_by TEXT NOT NULL,
    object_permission_id TEXT,
    created_at TIMESTAMP NOT NULL DEFAULT CURRENT_TIMESTAMP,
    updated_at TIMESTAMP NOT NULL DEFAULT CURRENT_TIMESTAMP,
    CONSTRAINT "LiteLLM_OrganizationTable_pkey" PRIMARY KEY (organization_id)
);
CREATE TABLE "LiteLLM_UserTable" (
    user_id TEXT NOT NULL,
    user_email TEXT,
    user_role TEXT,
    models TEXT[] DEFAULT ARRAY[]::TEXT[],
    metadata JSONB,
    spend DOUBLE PRECISION DEFAULT 0,
    created_at TIMESTAMP DEFAULT CURRENT_TIMESTAMP,
    updated_at TIMESTAMP DEFAULT CURRENT_TIMESTAMP,
    CONSTRAINT "LiteLLM_UserTable_pkey" PRIMARY KEY (user_id)
);
CREATE TABLE "LiteLLM_TeamTable" (
    team_id TEXT NOT NULL,
    team_alias TEXT,
    organization_id TEXT,
    CONSTRAINT "LiteLLM_TeamTable_pkey" PRIMARY KEY (team_id)
);
CREATE TABLE "LiteLLM_OrganizationMembership" (
    user_id TEXT NOT NULL,
    organization_id TEXT NOT NULL,
    user_role TEXT,
    spend DOUBLE PRECISION DEFAULT 0.0,
    budget_id TEXT,
    created_at TIMESTAMP NOT NULL DEFAULT CURRENT_TIMESTAMP,
    updated_at TIMESTAMP NOT NULL DEFAULT CURRENT_TIMESTAMP,
    CONSTRAINT "LiteLLM_OrganizationMembership_pkey" PRIMARY KEY (user_id, organization_id)
);
"#;

const SEED_BUDGET_SQL: &str = r#"INSERT INTO "LiteLLM_BudgetTable" (budget_id, max_budget, created_by, updated_by) VALUES ($1, $2, 'seed', 'seed')"#;
const SEED_ORGANIZATION_SQL: &str = r#"INSERT INTO "LiteLLM_OrganizationTable" (organization_id, organization_alias, budget_id, created_by, updated_by) VALUES ($1, $2, $3, 'seed', 'seed')"#;
const SEED_MEMBERSHIP_SQL: &str = r#"INSERT INTO "LiteLLM_OrganizationMembership" (user_id, organization_id, user_role) VALUES ($1, $2, $3)"#;
const SEED_USER_SQL: &str =
    r#"INSERT INTO "LiteLLM_UserTable" (user_id, user_email, user_role) VALUES ($1, $2, 'user')"#;

#[derive(Parser)]
struct Environment {
    #[arg(long, env = "POSTGRES_TEST_URL")]
    url: Option<String>,
}

struct TestDatabase {
    fixture: PostgresFixture,
    pool: Pool,
    store: Arc<PostgresStore>,
}

impl TestDatabase {
    async fn start() -> Self {
        let url = Environment::parse_from(["b1212-organization-read-tests"])
            .url
            .map(SecretString::from);
        let fixture =
            PostgresFixture::provision_with_statements(url.as_ref(), vec![SCHEMA.to_owned()])
                .resolve()
                .await
                .unwrap();
        let manager = Manager::new(fixture.options.url.expose_secret().parse().unwrap(), NoTls);
        let pool = Pool::builder(manager).max_size(2).build().unwrap();
        let store = Arc::new(PostgresStore {
            pool: Some(pool.clone()),
        });
        Self {
            fixture,
            pool,
            store,
        }
    }

    fn read(&self) -> PostgresOrganizationStore {
        PostgresOrganizationStore {
            store: Arc::clone(&self.store),
        }
    }

    async fn execute(&self, sql: &str, params: &[&(dyn ToSql + Sync)]) {
        let client = self.pool.get().await.unwrap();
        client.execute(sql, params).await.unwrap();
    }

    async fn close(self) {
        self.pool.close();
        self.fixture.close_async().await.unwrap();
    }

    async fn budget(&self, budget_id: &str, max_budget: Option<f64>) {
        self.execute(SEED_BUDGET_SQL, &[&budget_id, &max_budget])
            .await;
    }

    async fn organization(&self, organization_id: &str, alias: &str, budget_id: &str) {
        self.execute(
            SEED_ORGANIZATION_SQL,
            &[&organization_id, &alias, &budget_id],
        )
        .await;
    }

    async fn membership(&self, user_id: &str, organization_id: &str, role: &str) {
        self.execute(SEED_MEMBERSHIP_SQL, &[&user_id, &organization_id, &role])
            .await;
    }

    async fn user(&self, user_id: &str, email: &str) {
        self.execute(SEED_USER_SQL, &[&user_id, &email]).await;
    }
}

#[tokio::test]
async fn membership_organization_ids_reads_only_the_callers_rows() {
    let database = TestDatabase::start().await;
    database.membership("u1", "o1", "org_admin").await;
    database.membership("u1", "o2", "org_user").await;
    database.membership("u2", "o3", "org_admin").await;
    let mut ids = database
        .read()
        .membership_organization_ids(Some("u1"))
        .await
        .unwrap();
    ids.sort();
    assert_eq!(ids, vec!["o1".to_owned(), "o2".to_owned()]);
    database.close().await;
}

#[tokio::test]
async fn find_organizations_projects_the_budget_members_and_alias_filter() {
    let database = TestDatabase::start().await;
    database.budget("b1", Some(10.5_f64)).await;
    database.organization("o1", "Acme", "b1").await;
    database.organization("o2", "beta", "b1").await;
    database.membership("u1", "o1", "org_admin").await;
    let store = database.read();
    let all = store
        .find_organizations(&OrganizationQuery {
            scope: OrganizationScope::All,
            alias: None,
        })
        .await
        .unwrap();
    assert_eq!(all.len(), 2);
    assert!(
        all.iter()
            .any(|row| row.table.organization_id.as_deref() == Some("o1"))
    );
    assert!(
        all.iter()
            .any(|row| row.table.organization_id.as_deref() == Some("o2"))
    );
    let exact = store
        .find_organizations(&OrganizationQuery {
            scope: OrganizationScope::Exact("o1".to_owned()),
            alias: Some("acme".to_owned()),
        })
        .await
        .unwrap();
    assert_eq!(exact.len(), 1);
    assert_eq!(exact[0].table.organization_alias.as_deref(), Some("Acme"));
    assert!(exact[0].table.litellm_budget_table.is_some());
    assert_eq!(exact[0].members.len(), 1);
    assert_eq!(exact[0].members[0].user_id, "u1");
    assert!(exact[0].members[0].user.is_none());
    assert!(exact[0].teams.is_empty());
    database.close().await;
}

#[tokio::test]
async fn find_organization_reads_the_user_row_and_returns_none_when_absent() {
    let database = TestDatabase::start().await;
    database.budget("b1", Some(5.0_f64)).await;
    database.organization("o1", "Acme", "b1").await;
    database.user("u1", "member@example.com").await;
    database.membership("u1", "o1", "org_admin").await;
    let store = database.read();
    let row = store
        .find_organization("o1")
        .await
        .unwrap()
        .expect("the seeded organization");
    assert_eq!(row.table.organization_id.as_deref(), Some("o1"));
    assert!(row.table.litellm_budget_table.is_some());
    assert_eq!(row.members.len(), 1);
    assert!(row.members[0].user.is_some());
    assert!(row.members[0].user_email.is_some());
    assert!(store.find_organization("missing").await.unwrap().is_none());
    database.close().await;
}

#[tokio::test]
async fn find_organizations_by_ids_projects_the_raw_rows() {
    let database = TestDatabase::start().await;
    database.budget("b1", Some(2.5_f64)).await;
    database.organization("o1", "Acme", "b1").await;
    database.organization("o2", "beta", "b1").await;
    let store = database.read();
    let rows = store
        .find_organizations_by_ids(&["o1".to_owned(), "missing".to_owned()])
        .await
        .unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].organization_id, "o1");
    assert!(rows[0].litellm_budget_table.is_some());
    assert!(rows[0].members.is_none());
    assert!(rows[0].teams.is_none());
    database.close().await;
}

#[tokio::test]
async fn storage_stale_plan_error_answers_503() {
    let database = TestDatabase::start().await;
    let client = database.pool.get().await.unwrap();
    let statement = client
        .prepare(r#"SELECT * FROM "LiteLLM_OrganizationTable""#)
        .await
        .unwrap();
    client
        .batch_execute(r#"ALTER TABLE "LiteLLM_OrganizationTable" ADD COLUMN "stale_probe" text"#)
        .await
        .unwrap();
    let driver = client
        .query(&statement, &[])
        .await
        .expect_err("the cached plan no longer matches the table");
    drop(client);
    let (status, body) =
        super::answer(OrganizationReadError::Storage(backend(driver)).into_response()).await;
    assert_eq!(status, 503);
    assert_eq!(
        body,
        super::json_object(
            r#"{"error":{"message":"Service Unavailable, the authentication database is temporarily unreachable. Please retry shortly.","type":"no_db_connection","param":"None","code":"503"}}"#
        )
    );
    database.close().await;
}
