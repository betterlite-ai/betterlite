use std::sync::Arc;

use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_postgres_fixture::connection::PostgresFixture;
use betterlite_postgres_fixture::sql::BASELINE;
use clap::Parser;
use deadpool_postgres::{Manager, Pool};
use secrecy::{ExposeSecret as _, SecretString};
use tokio_postgres::types::{FromSql, ToSql};
use tokio_postgres::{Config, NoTls};
use tokio_util::task::TaskTracker;

use crate::team_member_resets::postgres::PostgresMemberResets;

// B737's team lookup selects these four columns, which the fixture's baseline team table predates
const TEAM_COLUMNS: &str = r#"ALTER TABLE "LiteLLM_TeamTable"
    ADD COLUMN IF NOT EXISTS "team_member_permissions" TEXT[] DEFAULT ARRAY[]::TEXT[],
    ADD COLUMN IF NOT EXISTS "access_group_ids" TEXT[] DEFAULT ARRAY[]::TEXT[],
    ADD COLUMN IF NOT EXISTS "policies" TEXT[] DEFAULT ARRAY[]::TEXT[],
    ADD COLUMN IF NOT EXISTS "default_team_member_models" TEXT[] DEFAULT ARRAY[]::TEXT[]"#;

// the failure stage table and the update trigger's body, as B860's bulk-removal tests inject them
const FAILURES: &str = r#"CREATE TABLE IF NOT EXISTS test_failures ("stage" TEXT NOT NULL);
CREATE OR REPLACE FUNCTION test_fail_membership_update() RETURNS TRIGGER AS $$
BEGIN
    IF EXISTS (SELECT 1 FROM test_failures WHERE "stage" = 'membership') THEN
        RAISE EXCEPTION 'injected failure at membership';
    END IF;
    RETURN NEW;
END;
$$ LANGUAGE plpgsql;"#;

const INSERT_TEAM: &str = r#"INSERT INTO "LiteLLM_TeamTable" ("team_id", "metadata", "members_with_roles") VALUES ($1, $2::text::jsonb, '[]'::jsonb)"#;
const INSERT_BUDGET: &str = r#"INSERT INTO "LiteLLM_BudgetTable" ("budget_id", "max_budget", "created_by", "updated_by") VALUES ($1, $2, 'test', 'test')"#;
const INSERT_MEMBERSHIP: &str = r#"INSERT INTO "LiteLLM_TeamMembership" ("user_id", "team_id", "spend", "budget_id") VALUES ($1, $2, $3, $4)"#;
const SELECT_SPEND: &str =
    r#"SELECT "spend" FROM "LiteLLM_TeamMembership" WHERE "user_id" = $1 AND "team_id" = $2"#;
const SELECT_BUDGET: &str =
    r#"SELECT "budget_id" FROM "LiteLLM_TeamMembership" WHERE "user_id" = $1 AND "team_id" = $2"#;
const INSERT_FAILURE: &str = r#"INSERT INTO test_failures ("stage") VALUES ('membership')"#;
const TRIGGER: &str = r#"CREATE TRIGGER test_fail_membership BEFORE UPDATE ON "LiteLLM_TeamMembership" FOR EACH ROW EXECUTE FUNCTION test_fail_membership_update()"#;

#[derive(Parser)]
struct Environment {
    #[arg(long, env = "POSTGRES_TEST_URL")]
    url: Option<String>,
}

pub(super) struct Harness {
    fixture: PostgresFixture,
    pool: Pool,
    store: PostgresStore,
}

impl Harness {
    pub(super) async fn open() -> Self {
        let url = Environment::parse_from(["team-member-resets-tests"])
            .url
            .map(SecretString::from);
        let mut task = PostgresFixture::provision_with_statements(
            url.as_ref(),
            vec![
                BASELINE.to_owned(),
                TEAM_COLUMNS.to_owned(),
                FAILURES.to_owned(),
            ],
        );
        let fixture = task.resolve().await.unwrap();
        let config: Config = fixture.options.url.expose_secret().parse().unwrap();
        let pool = Pool::builder(Manager::new(config, NoTls)).build().unwrap();
        let store = PostgresStore {
            pool: Some(pool.clone()),
        };
        Self {
            fixture,
            pool,
            store,
        }
    }

    pub(super) fn resets(&self) -> PostgresMemberResets {
        PostgresMemberResets::new(
            &RoutedStores::writer_only(Arc::new(self.store.clone())),
            5.0_f64,
            TaskTracker::new(),
        )
    }

    async fn exec(&self, sql: &str, params: &[&(dyn ToSql + Sync)]) {
        let client = self.pool.get().await.unwrap();
        client.execute(sql, params).await.unwrap();
    }

    async fn one<T>(&self, sql: &str, params: &[&(dyn ToSql + Sync)]) -> T
    where
        T: for<'row> FromSql<'row>,
    {
        let client = self.pool.get().await.unwrap();
        client.query_one(sql, params).await.unwrap().get(0)
    }

    pub(super) async fn seed_member(
        &self,
        team_id: &str,
        user_id: &str,
        spend: f64,
        budget_id: Option<&str>,
    ) {
        let metadata = r#"{"team_member_budget_id": "default-1"}"#;
        self.exec(INSERT_TEAM, &[&team_id, &metadata]).await;
        self.exec(INSERT_MEMBERSHIP, &[&user_id, &team_id, &spend, &budget_id])
            .await;
    }

    pub(super) async fn seed_budget(&self, budget_id: &str, max_budget: Option<f64>) {
        self.exec(INSERT_BUDGET, &[&budget_id, &max_budget]).await;
    }

    pub(super) async fn spend(&self, team_id: &str, user_id: &str) -> f64 {
        self.one(SELECT_SPEND, &[&user_id, &team_id]).await
    }

    pub(super) async fn budget_id(&self, team_id: &str, user_id: &str) -> Option<String> {
        self.one(SELECT_BUDGET, &[&user_id, &team_id]).await
    }

    pub(super) async fn fail_membership_updates(&self) {
        self.exec(TRIGGER, &[]).await;
    }

    pub(super) async fn mark_failure(&self) {
        self.exec(INSERT_FAILURE, &[]).await;
    }

    pub(super) async fn close(self) {
        self.pool.close();
        self.fixture.close_async().await.unwrap();
    }
}
