use std::sync::Arc;

use betterlite_db::migration_ledger::baseline::{PACKAGED_CATALOGS, catalog_statements};
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_postgres_fixture::connection::PostgresFixture;
use chrono::{DateTime, SecondsFormat, TimeDelta, Utc};
use clap::Parser;
use deadpool_postgres::{Manager, Pool};
use rust_decimal::Decimal;
use secrecy::{ExposeSecret as _, SecretString};
use serde::Deserialize;
use tokio_postgres::NoTls;

use super::support::{call, decimal, proxy_admin};
use crate::key_spend_reset::fixtures::fakes::{FakeClock, ResetEvent};
use crate::key_spend_reset::fixtures::harness::Harness;
use crate::key_spend_reset::ports::KeyRows;
use crate::key_spend_reset::postgres::PostgresKeyRows;
use crate::key_spend_reset::service::KeySpendReset;

const PINNED_SEED: &str = "INSERT INTO \"LiteLLM_BudgetTable\" (\"budget_id\", \"max_budget\") VALUES ('budget-lower', 4.0); INSERT INTO \"LiteLLM_VerificationToken\" (\"token\", \"spend\", \"max_budget\", \"budget_id\", \"budget_limits\") VALUES ('key-pinned', 7.5, 10.0, 'budget-lower', to_jsonb('[{\"budget_duration\":\"1h\",\"model\":\"m\"}]'::text)); INSERT INTO \"LiteLLM_VerificationToken\" (\"token\", \"spend\") VALUES ('key-plain', 1.0)";
const FAILURE_SEED: &str = "INSERT INTO \"LiteLLM_VerificationToken\" (\"token\", \"spend\", \"budget_limits\") VALUES ('key-spend-fail', 5.0, to_jsonb('[{\"budget_duration\":\"1h\"}]'::text)); INSERT INTO \"LiteLLM_VerificationToken\" (\"token\", \"spend\", \"budget_limits\") VALUES ('key-window-fail', 5.0, to_jsonb('[{\"budget_duration\":\"1h\"}]'::text)); INSERT INTO \"LiteLLM_VerificationToken\" (\"token\", \"spend\", \"budget_limits\") VALUES ('key-broadcast-fail', 5.0, to_jsonb('[{\"budget_duration\":\"1h\"}]'::text)); INSERT INTO \"LiteLLM_VerificationToken\" (\"token\", \"spend\", \"budget_limits\") VALUES ('key-evict-fail', 5.0, to_jsonb('[{\"budget_duration\":\"1h\"}]'::text))";
const FAILURE_TRIGGERS: &str = "CREATE FUNCTION fail_reset_spend() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RAISE EXCEPTION 'spend blocked'; END $$; CREATE TRIGGER fail_reset_spend BEFORE UPDATE ON \"LiteLLM_VerificationToken\" FOR EACH ROW WHEN (OLD.\"token\" = 'key-spend-fail') EXECUTE FUNCTION fail_reset_spend(); CREATE FUNCTION fail_reset_windows() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RAISE EXCEPTION 'window blocked'; END $$; CREATE TRIGGER fail_reset_windows BEFORE UPDATE ON \"LiteLLM_VerificationToken\" FOR EACH ROW WHEN (OLD.\"token\" = 'key-window-fail' AND NEW.\"budget_limits\" IS DISTINCT FROM OLD.\"budget_limits\") EXECUTE FUNCTION fail_reset_windows()";

#[derive(Parser)]
struct Environment {
    #[arg(long, env = "POSTGRES_TEST_URL")]
    url: Option<String>,
}

struct Database {
    store: Arc<PostgresStore>,
    fixture: PostgresFixture,
}

impl Database {
    async fn provision() -> Self {
        let url = Environment::parse_from(["key-spend-reset-postgres-tests"])
            .url
            .map(SecretString::from);
        let statements = catalog_statements(&PACKAGED_CATALOGS).expect("the migration text");
        let fixture = PostgresFixture::provision_with_statements(url.as_ref(), statements)
            .resolve()
            .await
            .expect("the database fixture");
        let target = fixture
            .options
            .url
            .expose_secret()
            .parse()
            .expect("the database url");
        let pool = Pool::builder(Manager::new(target, NoTls))
            .max_size(2)
            .build()
            .expect("the database pool");
        Self {
            store: Arc::new(PostgresStore { pool: Some(pool) }),
            fixture,
        }
    }

    async fn execute(&self, sql: &str) {
        self.store
            .session()
            .await
            .unwrap()
            .batch_execute(sql)
            .await
            .unwrap();
    }

    async fn token_state(&self, token: &str) -> (Decimal, Option<String>) {
        let client = self.store.session().await.unwrap();
        let row = client
            .query_one(
                "SELECT \"spend\", \"budget_limits\" #>> '{}' FROM \"LiteLLM_VerificationToken\" WHERE \"token\" = $1",
                &[&token],
            )
            .await
            .unwrap();
        let stored: f64 = row.get(0);
        let spend = Decimal::try_from(stored).expect("a decimal spend");
        (spend, row.get(1))
    }

    async fn text_scalar(&self, sql: &str) -> Option<String> {
        let client = self.store.session().await.unwrap();
        let row = client.query_one(sql, &[]).await.unwrap();
        row.get(0)
    }

    async fn decimal_scalar(&self, sql: &str) -> Decimal {
        let client = self.store.session().await.unwrap();
        let row = client.query_one(sql, &[]).await.unwrap();
        let stored: f64 = row.get(0);
        Decimal::try_from(stored).expect("a decimal scalar")
    }

    async fn int_scalar(&self, sql: &str) -> i64 {
        let client = self.store.session().await.unwrap();
        let row = client.query_one(sql, &[]).await.unwrap();
        row.get(0)
    }

    async fn close(self) {
        let Self { store, fixture } = self;
        if let Some(pool) = store.pool.as_ref() {
            pool.close();
        }
        fixture.close_async().await.unwrap();
    }

    async fn assert_budget_limits_column(&self) {
        let catalog = self
            .int_scalar(
                "SELECT count(*) FROM information_schema.columns WHERE table_name = 'LiteLLM_VerificationToken' AND column_name = 'budget_limits' AND data_type = 'jsonb'",
            )
            .await;
        assert_eq!(catalog, 1);
    }
}

fn service<'deps>(rows: &'deps dyn KeyRows, fakes: &'deps Harness) -> KeySpendReset<'deps> {
    KeySpendReset {
        rows: Some(rows),
        teams: &fakes.teams,
        spend: &fakes.spend,
        transport: &fakes.transport,
        eviction: &fakes.eviction,
        clock: &fakes.clock,
        timezone: &fakes.timezone,
    }
}

#[derive(Deserialize)]
struct StoredWindow {
    #[serde(default)]
    reset_at: Option<String>,
}

fn at(base: DateTime<Utc>, seconds: i64) -> String {
    let delta = TimeDelta::try_seconds(seconds).expect("a small delta");
    base.checked_add_signed(delta)
        .expect("an in-range timestamp")
        .to_rfc3339_opts(SecondsFormat::Micros, false)
}

fn window_event(event: &ResetEvent) -> Option<&str> {
    match event {
        ResetEvent::Memory { key, .. }
        | ResetEvent::Redis { key, .. }
        | ResetEvent::Publish { key, .. } => Some(key.as_str()),
        ResetEvent::Find { .. }
        | ResetEvent::SpendWrite { .. }
        | ResetEvent::WindowWrite { .. }
        | ResetEvent::TeamRead { .. }
        | ResetEvent::Evict { .. } => None,
    }
}

pub(super) async fn pinned_rows() {
    let database = Database::provision().await;
    database.execute(PINNED_SEED).await;
    database.assert_budget_limits_column().await;
    let base = DateTime::from_timestamp(1_800_000_000, 0).expect("the clock base");
    let mut fakes = Harness::new(None);
    fakes.clock = FakeClock::new(base);
    let rows = PostgresKeyRows {
        store: database.store.as_ref(),
    };
    let reset = service(&rows, &fakes);
    assert_lower_budget_rejected(&reset, &database).await;
    assert_pinned_reset(&reset, &database, &fakes, base).await;
    assert_plain_reset(&reset, &database).await;
    database.close().await;
}

async fn assert_lower_budget_rejected(reset: &KeySpendReset<'_>, database: &Database) {
    let error = reset
        .reset(&proxy_admin(), &call("key-pinned", decimal("5")))
        .await
        .expect_err("above the linked budget");
    assert_eq!(error.to_string(), "reset_to (5) must be <= budget (4)");
    assert_eq!(error.status(), Some(400));
    assert_eq!(database.token_state("key-pinned").await.0, decimal("7.5"));
}

async fn assert_pinned_reset(
    reset: &KeySpendReset<'_>,
    database: &Database,
    fakes: &Harness,
    base: DateTime<Utc>,
) {
    let response = reset
        .reset(&proxy_admin(), &call("key-pinned", decimal("1")))
        .await
        .expect("inside both ceilings");
    assert_eq!(response.key_hash, "key-pinned");
    assert_eq!(response.spend, decimal("1"));
    assert_eq!(response.previous_spend, decimal("7.5"));
    assert_eq!(response.max_budget, Some(decimal("10")));
    assert_eq!(response.budget_reset_at, None);
    let (spend, limits) = database.token_state("key-pinned").await;
    assert_eq!(spend, decimal("1"));
    let windows: Vec<StoredWindow> =
        serde_json::from_str(&limits.expect("the persisted window text"))
            .expect("the window array");
    let first = windows.first().expect("one persisted window");
    assert_eq!(first.reset_at.as_deref(), Some(at(base, 3_600).as_str()));
    let kind = database
        .text_scalar(
            "SELECT jsonb_typeof(\"budget_limits\")::text FROM \"LiteLLM_VerificationToken\" WHERE \"token\" = 'key-pinned'",
        )
        .await;
    assert_eq!(kind.as_deref(), Some("string"));
    let budget = database
        .decimal_scalar(
            "SELECT \"max_budget\" FROM \"LiteLLM_BudgetTable\" WHERE \"budget_id\" = 'budget-lower'",
        )
        .await;
    assert_eq!(budget, decimal("4"));
    assert!(fakes.events().iter().any(|event| matches!(
        event,
        ResetEvent::Memory { key, value, .. }
            if key == "spend:key:key-pinned:window:1h" && *value == 0.0_f64
    )));
}

async fn assert_plain_reset(reset: &KeySpendReset<'_>, database: &Database) {
    let response = reset
        .reset(&proxy_admin(), &call("key-plain", decimal("0")))
        .await
        .expect("a key without a budget relation");
    assert_eq!(response.previous_spend, decimal("1"));
    assert_eq!(response.max_budget, None);
    assert_eq!(database.token_state("key-plain").await.0, decimal("0"));
}

pub(super) async fn failure_effects() {
    let database = Database::provision().await;
    database.execute(FAILURE_SEED).await;
    database.execute(FAILURE_TRIGGERS).await;
    let rows = PostgresKeyRows {
        store: database.store.as_ref(),
    };
    spend_failure(&database, &rows).await;
    window_failure(&database, &rows).await;
    counter_failure(&database, &rows).await;
    eviction_failure(&database, &rows).await;
    database.close().await;
}

async fn spend_failure(database: &Database, rows: &dyn KeyRows) {
    let fakes = Harness::new(None);
    let reset = service(rows, &fakes);
    let error = reset
        .reset(&proxy_admin(), &call("key-spend-fail", decimal("1")))
        .await
        .expect_err("the spend trigger");
    assert_eq!(error.status(), None);
    assert!(fakes.events().is_empty());
    let (spend, limits) = database.token_state("key-spend-fail").await;
    assert_eq!(spend, decimal("5"));
    assert!(!limits.expect("the seeded windows").contains("reset_at"));
}

async fn window_failure(database: &Database, rows: &dyn KeyRows) {
    let fakes = Harness::new(None);
    let reset = service(rows, &fakes);
    let error = reset
        .reset(&proxy_admin(), &call("key-window-fail", decimal("1")))
        .await
        .expect_err("the window trigger");
    assert_eq!(error.status(), None);
    let (spend, limits) = database.token_state("key-window-fail").await;
    assert_eq!(spend, decimal("1"));
    assert!(!limits.expect("the seeded windows").contains("reset_at"));
    let events = fakes.events();
    assert!(events.iter().any(|event| matches!(
        event,
        ResetEvent::Memory { key, .. } if key == "spend:key:key-window-fail"
    )));
    assert!(
        !events
            .iter()
            .any(|event| window_event(event).is_some_and(|key| key.contains(":window:")))
    );
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, ResetEvent::Evict { .. }))
    );
}

async fn counter_failure(database: &Database, rows: &dyn KeyRows) {
    let mut fakes = Harness::new(None);
    fakes.spend.memory_fails = true;
    let reset = service(rows, &fakes);
    let error = reset
        .reset(&proxy_admin(), &call("key-broadcast-fail", decimal("1")))
        .await
        .expect_err("the counter memory tier");
    assert_eq!(error.status(), None);
    let (spend, limits) = database.token_state("key-broadcast-fail").await;
    assert_eq!(spend, decimal("1"));
    assert!(!limits.expect("the seeded windows").contains("reset_at"));
    assert!(
        !fakes
            .events()
            .iter()
            .any(|event| matches!(event, ResetEvent::Evict { .. }))
    );
}

async fn eviction_failure(database: &Database, rows: &dyn KeyRows) {
    let mut fakes = Harness::new(None);
    fakes.eviction.failing = true;
    let reset = service(rows, &fakes);
    let response = reset
        .reset(&proxy_admin(), &call("key-evict-fail", decimal("1")))
        .await
        .expect("a failed eviction is best effort");
    assert_eq!(response.spend, decimal("1"));
    let (spend, limits) = database.token_state("key-evict-fail").await;
    assert_eq!(spend, decimal("1"));
    assert!(limits.expect("the persisted windows").contains("reset_at"));
    let events = fakes.events();
    assert!(events.iter().any(|event| matches!(
        event,
        ResetEvent::Evict { hashed } if hashed == "key-evict-fail"
    )));
    assert!(events.iter().any(|event| matches!(
        event,
        ResetEvent::Memory { key, value, .. }
            if key == "spend:key:key-evict-fail:window:1h" && *value == 0.0_f64
    )));
}
