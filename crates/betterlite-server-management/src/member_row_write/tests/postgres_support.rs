use std::sync::Arc;

use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::user_repository::projection::decode_user_record;
use betterlite_postgres_fixture::connection::PostgresFixture;
use betterlite_postgres_fixture::pinned_schema;
use clap::Parser;
use deadpool_postgres::{Manager, Pool};
use rust_decimal::Decimal;
use secrecy::{ExposeSecret as _, SecretString};
use tokio_postgres::types::{FromSql, ToSql};
use tokio_postgres::{Config, NoTls};

use crate::member_row_write::store::PostgresMemberTables;

// the failure stage table and the triggers that fail one write step at a time
const FAILURES: &str = r#"CREATE TABLE IF NOT EXISTS test_failures ("stage" TEXT NOT NULL);
CREATE OR REPLACE FUNCTION test_fail_user_insert() RETURNS TRIGGER AS $$
BEGIN
    IF EXISTS (SELECT 1 FROM test_failures WHERE "stage" = 'user') THEN
        RAISE EXCEPTION 'injected failure at user insert';
    END IF;
    RETURN NEW;
END;
$$ LANGUAGE plpgsql;
CREATE OR REPLACE FUNCTION test_fail_user_append() RETURNS TRIGGER AS $$
BEGIN
    IF NEW."teams" IS DISTINCT FROM OLD."teams"
        AND EXISTS (SELECT 1 FROM test_failures WHERE "stage" = 'append') THEN
        RAISE EXCEPTION 'injected failure at teams append';
    END IF;
    RETURN NEW;
END;
$$ LANGUAGE plpgsql;
CREATE OR REPLACE FUNCTION test_fail_membership_insert() RETURNS TRIGGER AS $$
BEGIN
    IF EXISTS (SELECT 1 FROM test_failures WHERE "stage" = 'membership') THEN
        RAISE EXCEPTION 'injected failure at membership insert';
    END IF;
    RETURN NEW;
END;
$$ LANGUAGE plpgsql;
CREATE TRIGGER test_fail_user_insert BEFORE INSERT ON "LiteLLM_UserTable" FOR EACH ROW EXECUTE FUNCTION test_fail_user_insert();
CREATE TRIGGER test_fail_user_append BEFORE UPDATE ON "LiteLLM_UserTable" FOR EACH ROW EXECUTE FUNCTION test_fail_user_append();
CREATE TRIGGER test_fail_membership_insert BEFORE INSERT ON "LiteLLM_TeamMembership" FOR EACH ROW EXECUTE FUNCTION test_fail_membership_insert();"#;

const INSERT_USER: &str = r#"INSERT INTO "LiteLLM_UserTable" ("user_id", "user_email", "teams", "models", "max_budget", "user_role", "budget_duration") VALUES ($1, $2, $3, $4, $5::text::float8, $6, $7)"#;
const INSERT_USER_WITH_NAN: &str = r#"INSERT INTO "LiteLLM_UserTable" ("user_id", "user_email", "teams", "models", "max_budget") VALUES ($1, $2, ARRAY[]::TEXT[], ARRAY[]::TEXT[], 'NaN'::float8)"#;
const INSERT_BUDGET: &str = r#"INSERT INTO "LiteLLM_BudgetTable" ("budget_id", "created_by", "updated_by") VALUES ($1, 'test', 'test')"#;
const INSERT_MEMBERSHIP: &str = r#"INSERT INTO "LiteLLM_TeamMembership" ("user_id", "team_id", "budget_id") VALUES ($1, $2, $3)"#;
const INSERT_FAILURE: &str = r#"INSERT INTO test_failures ("stage") VALUES ($1)"#;
const SELECT_USER: &str =
    r#"SELECT row_to_json(u)::text FROM "LiteLLM_UserTable" u WHERE u."user_id" = $1"#;

#[derive(Parser)]
struct Environment {
    #[arg(long, env = "POSTGRES_TEST_URL")]
    url: Option<String>,
}

pub(super) struct UserSeed<'seed> {
    pub user_id: &'seed str,
    pub email: Option<&'seed str>,
    pub teams: &'seed [String],
    pub models: &'seed [String],
    pub max_budget: Option<Decimal>,
    pub user_role: Option<&'seed str>,
    pub budget_duration: Option<&'seed str>,
}

pub(super) struct Harness {
    fixture: PostgresFixture,
    pool: Pool,
    stores: RoutedStores,
}

impl Harness {
    pub(super) async fn open() -> Self {
        let url = Environment::parse_from(["member-row-write-tests"])
            .url
            .map(SecretString::from);
        let mut statements = pinned_schema::statements()
            .await
            .expect("the pinned schema statements");
        statements.push(FAILURES.to_owned());
        let fixture = PostgresFixture::provision_with_statements(url.as_ref(), statements)
            .resolve()
            .await
            .expect("a provisioned database");
        let config: Config = fixture
            .options
            .url
            .expose_secret()
            .parse()
            .expect("the database url");
        let pool = Pool::builder(Manager::new(config, NoTls))
            .build()
            .expect("the connection pool");
        let stores = RoutedStores::writer_only(Arc::new(PostgresStore {
            pool: Some(pool.clone()),
        }));
        Self {
            fixture,
            pool,
            stores,
        }
    }

    pub(super) fn tables(&self) -> PostgresMemberTables<'_> {
        PostgresMemberTables::new(&self.stores)
    }

    pub(super) async fn client(&self) -> deadpool_postgres::Client {
        self.pool.get().await.expect("a pooled connection")
    }

    pub(super) async fn exec(&self, sql: &str, params: &[&(dyn ToSql + Sync)]) {
        let client = self.client().await;
        client.execute(sql, params).await.expect("the statement");
    }

    pub(super) async fn one<T>(&self, sql: &str, params: &[&(dyn ToSql + Sync)]) -> T
    where
        T: for<'row> FromSql<'row>,
    {
        let client = self.client().await;
        client.query_one(sql, params).await.expect("the row").get(0)
    }

    pub(super) async fn all<T>(&self, sql: &str, params: &[&(dyn ToSql + Sync)]) -> Vec<T>
    where
        T: for<'row> FromSql<'row>,
    {
        let client = self.client().await;
        client
            .query(sql, params)
            .await
            .expect("the rows")
            .into_iter()
            .map(|row| row.get(0))
            .collect()
    }

    pub(super) async fn user(&self, user_id: &str) -> Option<LiteLLMUserTable> {
        let client = self.client().await;
        let text: Option<String> = client
            .query_opt(SELECT_USER, &[&user_id])
            .await
            .expect("the row")
            .map(|row| row.get(0));
        decode_user_record(text?.as_bytes()).expect("a decodable user row")
    }

    pub(super) async fn seed_user(&self, seed: &UserSeed<'_>) {
        let max_budget = seed.max_budget.as_ref().map(ToString::to_string);
        self.exec(
            INSERT_USER,
            &[
                &seed.user_id,
                &seed.email,
                &seed.teams,
                &seed.models,
                &max_budget,
                &seed.user_role,
                &seed.budget_duration,
            ],
        )
        .await;
    }

    pub(super) async fn seed_nan_user(&self, user_id: &str, email: &str) {
        self.exec(INSERT_USER_WITH_NAN, &[&user_id, &email]).await;
    }

    pub(super) async fn seed_budget(&self, budget_id: &str) {
        self.exec(INSERT_BUDGET, &[&budget_id]).await;
    }

    pub(super) async fn seed_membership(
        &self,
        user_id: &str,
        team_id: &str,
        budget_id: Option<&str>,
    ) {
        self.exec(INSERT_MEMBERSHIP, &[&user_id, &team_id, &budget_id])
            .await;
    }

    pub(super) async fn fail_at(&self, stage: &str) {
        self.exec(INSERT_FAILURE, &[&stage]).await;
    }

    pub(super) async fn close(self) {
        self.pool.close();
        self.fixture
            .close_async()
            .await
            .expect("the database drops");
    }
}
