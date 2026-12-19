#![cfg(test)]

use betterlite_postgres_fixture::connection::PostgresFixture;
use betterlite_test_ports::refused_port::RefusedPort;
use chrono::{DateTime, NaiveDateTime, TimeZone as _, Utc};
use clap::Parser as _;
use deadpool_postgres::{Manager, Pool};
use rust_decimal::Decimal;
use secrecy::{ExposeSecret as _, SecretString};
use tokio::task::yield_now;
use tokio_postgres::{Config, NoTls, Row};

use super::{GuardrailRollupError, PostgresGuardrailRollups};
use crate::guardrail_usage_rollups::{
    GuardrailCounts, GuardrailIndexRow, GuardrailRollupFailure as _, GuardrailRollupSink as _,
    MetricsKey, UsageUnitIncrement, UsageUnitKey,
};
use crate::migration_ledger::baseline::{PACKAGED_CATALOGS, catalog_statements};
use crate::postgres_store::session::PostgresStore;

const INDEX_ROWS_SQL: &str = r#"SELECT request_id, guardrail_id, policy_id, start_time FROM "LiteLLM_SpendLogGuardrailIndex" ORDER BY request_id, guardrail_id"#;
const METRICS_SQL: &str = r#"SELECT guardrail_id, date, requests_evaluated, passed_count, blocked_count, flagged_count, updated_at > TIMESTAMP '2001-01-01' AS refreshed FROM "LiteLLM_DailyGuardrailMetrics" ORDER BY guardrail_id, date"#;
const UNITS_SQL: &str = r#"SELECT units, cost::text AS cost, untracked_units, updated_at > TIMESTAMP '2001-01-01' AS refreshed FROM "LiteLLM_DailyGuardrailUsageUnits" ORDER BY guardrail_id, date"#;
const STALE_METRICS_SQL: &str =
    r#"UPDATE "LiteLLM_DailyGuardrailMetrics" SET updated_at = TIMESTAMP '2000-01-01'"#;
const STALE_UNITS_SQL: &str =
    r#"UPDATE "LiteLLM_DailyGuardrailUsageUnits" SET updated_at = TIMESTAMP '2000-01-01'"#;
const NULL_COST_SQL: &str = r#"INSERT INTO "LiteLLM_DailyGuardrailUsageUnits" (guardrail_id, date, team_id, api_key, usage_unit, units, cost, untracked_units, updated_at) VALUES ('g1', '2026-01-02', 'team-1', 'sk-1', 'contentPolicyUnits', 4, NULL, 1, TIMESTAMP '2000-01-01')"#;
const DROP_METRICS_SQL: &str = r#"DROP TABLE "LiteLLM_DailyGuardrailMetrics""#;

type IndexRow = (String, String, Option<String>, NaiveDateTime);
type MetricsRow = (String, String, i64, i64, i64, i64, bool);
type UnitsRow = (i64, Option<String>, i64, bool);

#[derive(clap::Parser)]
struct Environment {
    #[arg(long, env = "POSTGRES_TEST_URL")]
    url: Option<String>,
}

struct Database {
    fixture: PostgresFixture,
    sink: PostgresGuardrailRollups,
}

impl Database {
    async fn open() -> Self {
        let url = Environment::parse_from(["guardrail-rollups-tests"])
            .url
            .map(SecretString::from);
        let fixture = PostgresFixture::provision_with_statements(
            url.as_ref(),
            catalog_statements(&PACKAGED_CATALOGS).unwrap(),
        )
        .resolve()
        .await
        .unwrap();
        let config: Config = fixture.options.url.expose_secret().parse().unwrap();
        let sink = PostgresGuardrailRollups {
            store: pooled(config),
        };
        Self { fixture, sink }
    }

    async fn execute(&self, sql: &str) {
        let client = self.sink.store.session().await.unwrap();
        client.batch_execute(sql).await.unwrap();
    }

    async fn rows(&self, sql: &str) -> Vec<Row> {
        let client = self.sink.store.session().await.unwrap();
        client.query(sql, &[]).await.unwrap()
    }

    async fn index_rows(&self) -> Vec<IndexRow> {
        let rows = self.rows(INDEX_ROWS_SQL).await;
        rows.iter()
            .map(|row| (row.get(0), row.get(1), row.get(2), row.get(3)))
            .collect()
    }

    async fn metrics(&self) -> Vec<MetricsRow> {
        let rows = self.rows(METRICS_SQL).await;
        rows.iter()
            .map(|row| {
                (
                    row.get(0),
                    row.get(1),
                    row.get(2),
                    row.get(3),
                    row.get(4),
                    row.get(5),
                    row.get(6),
                )
            })
            .collect()
    }

    async fn units(&self) -> Vec<UnitsRow> {
        let rows = self.rows(UNITS_SQL).await;
        rows.iter()
            .map(|row| (row.get(0), row.get(1), row.get(2), row.get(3)))
            .collect()
    }

    async fn close(self) {
        if let Some(pool) = &self.sink.store.pool {
            pool.close();
        }
        yield_now().await;
        self.fixture.close_async().await.unwrap();
    }
}

fn pooled(config: Config) -> PostgresStore {
    let pool = Pool::builder(Manager::new(config, NoTls))
        .max_size(1)
        .build()
        .unwrap();
    PostgresStore { pool: Some(pool) }
}

fn started() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 1, 2, 3, 4, 5).unwrap()
}

fn index_row(request_id: &str, policy_id: Option<&str>) -> GuardrailIndexRow {
    GuardrailIndexRow::new(
        request_id.to_owned(),
        "g1".to_owned(),
        policy_id.map(ToOwned::to_owned),
        started(),
    )
}

fn metrics_key() -> MetricsKey {
    MetricsKey {
        guardrail_id: "g1".to_owned(),
        date: "2026-01-02".to_owned(),
    }
}

fn unit_key() -> UsageUnitKey {
    UsageUnitKey {
        guardrail_id: "g1".to_owned(),
        date: "2026-01-02".to_owned(),
        team_id: "team-1".to_owned(),
        api_key: "sk-1".to_owned(),
        usage_unit: "contentPolicyUnits".to_owned(),
    }
}

const fn counts(evaluated: i64, passed: i64, blocked: i64, flagged: i64) -> GuardrailCounts {
    GuardrailCounts {
        requests_evaluated: evaluated,
        passed_count: passed,
        blocked_count: blocked,
        flagged_count: flagged,
    }
}

const fn increment(units: i64, cost: Decimal, untracked_units: i64) -> UsageUnitIncrement {
    UsageUnitIncrement {
        units,
        cost,
        untracked_units,
    }
}

#[tokio::test]
async fn postgres_rollups_skip_a_duplicate_index_row() {
    let database = Database::open().await;
    database
        .sink
        .create_index_rows(&[index_row("req-1", Some("p1"))])
        .await
        .unwrap();
    database
        .sink
        .create_index_rows(&[index_row("req-1", Some("p1")), index_row("req-2", None)])
        .await
        .unwrap();
    let start = started().naive_utc();
    assert_eq!(
        database.index_rows().await,
        vec![
            (
                "req-1".to_owned(),
                "g1".to_owned(),
                Some("p1".to_owned()),
                start
            ),
            ("req-2".to_owned(), "g1".to_owned(), None, start),
        ]
    );
    database.close().await;
}

#[tokio::test]
async fn postgres_rollups_add_to_the_daily_counts() {
    let database = Database::open().await;
    let key = metrics_key();
    database
        .sink
        .upsert_metrics(&key, counts(2, 1, 1, 0))
        .await
        .unwrap();
    let unit = unit_key();
    database
        .sink
        .upsert_units(&unit, &increment(2, Decimal::new(5, 1), 1))
        .await
        .unwrap();
    database.execute(STALE_METRICS_SQL).await;
    database.execute(STALE_UNITS_SQL).await;
    database
        .sink
        .upsert_metrics(&key, counts(3, 1, 0, 2))
        .await
        .unwrap();
    database
        .sink
        .upsert_units(&unit, &increment(3, Decimal::new(25, 2), 4))
        .await
        .unwrap();
    assert_eq!(
        database.metrics().await,
        vec![(
            "g1".to_owned(),
            "2026-01-02".to_owned(),
            5_i64,
            2_i64,
            1_i64,
            2_i64,
            true
        )]
    );
    assert_eq!(
        database.units().await,
        vec![(5_i64, Some("0.75".to_owned()), 5_i64, true)]
    );
    database.close().await;
}

#[tokio::test]
async fn postgres_rollups_keep_a_null_cost_null() {
    let database = Database::open().await;
    database.execute(NULL_COST_SQL).await;
    database
        .sink
        .upsert_units(&unit_key(), &increment(2, Decimal::new(5, 1), 3))
        .await
        .unwrap();
    assert_eq!(database.units().await, vec![(6_i64, None, 4_i64, true)]);
    database.close().await;
}

#[tokio::test]
async fn postgres_rollups_retry_only_a_connect_failure() {
    let refused = RefusedPort::bind().unwrap();
    let address = format!(
        "host=127.0.0.1 port={} user=spend dbname=spend",
        refused.address.port()
    );
    let unreachable = PostgresGuardrailRollups {
        store: pooled(address.parse().unwrap()),
    };
    let connect = unreachable
        .upsert_metrics(&metrics_key(), counts(1, 1, 0, 0))
        .await
        .unwrap_err();
    assert!(matches!(connect, GuardrailRollupError::Connect(_)));
    assert!(connect.is_retry_safe());
    let database = Database::open().await;
    database.execute(DROP_METRICS_SQL).await;
    let statement = database
        .sink
        .upsert_metrics(&metrics_key(), counts(1, 1, 0, 0))
        .await
        .unwrap_err();
    assert!(matches!(statement, GuardrailRollupError::Statement(_)));
    assert!(!statement.is_retry_safe());
    database.close().await;
}
