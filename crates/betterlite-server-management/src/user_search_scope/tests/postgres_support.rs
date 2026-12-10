use betterlite_db::migration_ledger::baseline::{PACKAGED_CATALOGS, catalog_statements};
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_postgres_fixture::connection::PostgresFixture;
use clap::Parser;
use deadpool_postgres::{Manager, Pool};
use secrecy::{ExposeSecret as _, SecretString};
use tokio_postgres::types::ToSql;
use tokio_postgres::{Config, NoTls};

const INSERT_USER: &str =
    r#"INSERT INTO "LiteLLM_UserTable" ("user_id", "user_email") VALUES ($1, $2)"#;
const INSERT_USER_AT: &str =
    r#"INSERT INTO "LiteLLM_UserTable" ("user_id", "created_at") VALUES ($1, $2::text::timestamp)"#;
const INSERT_BUDGET: &str = r#"INSERT INTO "LiteLLM_BudgetTable" ("budget_id", "created_by", "updated_by") VALUES ($1, 'test', 'test') ON CONFLICT ("budget_id") DO NOTHING"#;
const INSERT_ORGANIZATION: &str = r#"INSERT INTO "LiteLLM_OrganizationTable" ("organization_id", "organization_alias", "budget_id", "created_by", "updated_by") VALUES ($1, $1, $1, 'test', 'test') ON CONFLICT ("organization_id") DO NOTHING"#;
const INSERT_MEMBERSHIP: &str = r#"INSERT INTO "LiteLLM_OrganizationMembership" ("user_id", "organization_id", "user_role") VALUES ($1, $2, 'internal_user')"#;
const WRITE_SCOPE_FLAG: &str = r#"INSERT INTO "LiteLLM_UISettings" ("ui_settings", "updated_at") VALUES ($1::text::jsonb, CURRENT_TIMESTAMP) ON CONFLICT ("id") DO UPDATE SET "ui_settings" = EXCLUDED."ui_settings", "updated_at" = CURRENT_TIMESTAMP"#;

#[derive(Parser)]
struct Environment {
    #[arg(long, env = "POSTGRES_TEST_URL")]
    url: Option<String>,
}

// The packaged schema, so LiteLLM_UISettings and LiteLLM_OrganizationMembership exist as LiteLLM creates them.
pub(super) struct Harness {
    fixture: PostgresFixture,
    pool: Pool,
}

impl Harness {
    pub(super) async fn open() -> Self {
        let url = Environment::parse_from(["b1203-user-search-scope-tests"])
            .url
            .filter(|url| !url.is_empty())
            .map(SecretString::from);
        let statements = catalog_statements(&PACKAGED_CATALOGS).unwrap();
        let fixture = PostgresFixture::provision_with_statements(url.as_ref(), statements)
            .resolve()
            .await
            .unwrap();
        let config: Config = fixture.options.url.expose_secret().parse().unwrap();
        let pool = Pool::builder(Manager::new(config, NoTls))
            .max_size(4)
            .build()
            .unwrap();
        Self { fixture, pool }
    }

    pub(super) fn store(&self) -> PostgresStore {
        PostgresStore {
            pool: Some(self.pool.clone()),
        }
    }

    pub(super) async fn close(self) {
        self.pool.close();
        self.fixture.close_async().await.unwrap();
    }

    async fn exec(&self, sql: &str, params: &[&(dyn ToSql + Sync)]) {
        let client = self.pool.get().await.unwrap();
        client.execute(sql, params).await.unwrap();
    }

    pub(super) async fn seed_user(&self, user_id: &str, user_email: Option<&str>) {
        self.exec(INSERT_USER, &[&user_id, &user_email]).await;
    }

    pub(super) async fn seed_user_at(&self, user_id: &str, created_at: &str) {
        self.exec(INSERT_USER_AT, &[&user_id, &created_at]).await;
    }

    pub(super) async fn seed_membership(&self, user_id: &str, organization_id: &str) {
        self.exec(INSERT_BUDGET, &[&organization_id]).await;
        self.exec(INSERT_ORGANIZATION, &[&organization_id]).await;
        self.exec(INSERT_MEMBERSHIP, &[&user_id, &organization_id])
            .await;
    }

    pub(super) async fn set_scope_flag(&self, flag: bool) {
        let stored = format!(r#"{{"scope_user_search_to_org": {flag}}}"#);
        self.exec(WRITE_SCOPE_FLAG, &[&stored]).await;
    }
}
