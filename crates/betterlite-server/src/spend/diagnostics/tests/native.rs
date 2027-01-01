use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::sync::Arc;

use betterlite_config::sections::database_urls::Settings as DatabaseUrlSettings;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_postgres_fixture::connection::PostgresFixture;
use betterlite_secret_managers::secret_lookup::SecretLookup;
use chrono::{DateTime, NaiveDate, TimeZone as _, Utc};
use clap::Parser;
use deadpool_postgres::{Manager, Pool};
use rust_decimal::Decimal;
use secrecy::{ExposeSecret as _, SecretString};
use tokio_postgres::NoTls;

use crate::spend::diagnostics::refresh::{MaterializedViewRefresh as _, PostgresViewRefresh};
use crate::spend::diagnostics::store::{
    ChartRequest, DiagnosticsStore as _, EndUserSpendRequest, PostgresDiagnosticsStore,
};

const SCHEMA_SQL: &str = r#"
CREATE TABLE "LiteLLM_ErrorLogs" (
    id TEXT PRIMARY KEY,
    "startTime" TIMESTAMP(3) NOT NULL,
    api_base TEXT NOT NULL DEFAULT '',
    model_group TEXT NOT NULL DEFAULT '',
    status_code TEXT NOT NULL DEFAULT ''
);
CREATE TABLE "LiteLLM_SpendLogs" (
    request_id TEXT PRIMARY KEY,
    api_key TEXT NOT NULL DEFAULT '',
    spend DOUBLE PRECISION NOT NULL DEFAULT 0,
    "startTime" TIMESTAMP(3) NOT NULL,
    end_user TEXT
);
CREATE TABLE "LiteLLM_VerificationToken" (
    token TEXT PRIMARY KEY,
    spend DOUBLE PRECISION NOT NULL DEFAULT 0
);
CREATE TABLE "LiteLLM_TeamTable" (
    team_id TEXT PRIMARY KEY,
    spend DOUBLE PRECISION NOT NULL DEFAULT 0
);
"#;

const ERROR_ROWS_SQL: &str = r#"
INSERT INTO "LiteLLM_ErrorLogs" (id, "startTime", api_base, model_group, status_code) VALUES
    ('a', '2024-01-01 00:00:00', 'https://one', 'gpt-4', '429'),
    ('b', '2024-01-01 23:59:59', 'https://one', 'gpt-4', '429'),
    ('c', '2024-01-02 00:00:00', 'https://two', 'gpt-4', '429'),
    ('d', '2024-01-02 23:59:59', 'https://two', 'gpt-4', '429'),
    ('e', '2024-01-03 00:00:00', 'https://one', 'gpt-4', '429'),
    ('f', '2023-12-31 23:59:59', 'https://one', 'gpt-4', '429'),
    ('g', '2024-01-01 12:00:00', 'https://one', 'gpt-4', '400'),
    ('h', '2024-01-01 12:00:00', 'https://one', 'gpt-3.5', '429')
"#;

const ALL_END_USERS_ROWS_SQL: &str = r#"
INSERT INTO "LiteLLM_SpendLogs" (request_id, api_key, spend, "startTime", end_user) VALUES
    ('r1', 'k', 1.0, '2024-01-01 10:00:00', 'alice'),
    ('r2', 'k', 1.0, '2024-01-01 11:00:00', 'bob'),
    ('r3', 'k', 1.0, '2024-01-01 12:00:00', 'alice'),
    ('r4', 'k', 1.0, '2024-01-01 13:00:00', NULL)
"#;

const RESET_ROWS_SQL: &str = r#"
INSERT INTO "LiteLLM_VerificationToken" (token, spend) VALUES ('k1', 10), ('k2', 20);
INSERT INTO "LiteLLM_TeamTable" (team_id, spend) VALUES ('t1', 5);
"#;

const END_USER_ROWS_SQL: &str = r#"
INSERT INTO "LiteLLM_SpendLogs" (request_id, api_key, spend, "startTime", end_user) VALUES
    ('r1', 'sk-one', 1.0, '2024-01-01 00:00:00', 'alice'),
    ('r2', 'sk-one', 2.0, '2024-01-01 23:59:59', 'alice'),
    ('r3', 'sk-two', 10.0, '2024-01-01 12:00:00', 'alice'),
    ('r4', 'sk-one', 0.5, '2024-01-02 00:00:00', 'bob'),
    ('r5', 'sk-one', 5.0, '2024-01-03 00:00:00', 'carol'),
    ('r6', 'sk-one', 4.0, '2024-01-01 06:00:00', NULL)
"#;

const VIEW_ROWS_SQL: &str = r#"
INSERT INTO "LiteLLM_SpendLogs" (request_id, api_key, spend, "startTime", end_user) VALUES
    ('r1', 'k', 1.0, '2024-01-01 10:00:00', 'alice'),
    ('r2', 'k', 2.0, '2024-01-01 11:00:00', 'bob');
CREATE MATERIALIZED VIEW "MonthlyGlobalSpend" AS
    SELECT date_trunc('day', "startTime")::date AS date, SUM(spend) AS spend
    FROM "LiteLLM_SpendLogs"
    GROUP BY 1
"#;

#[derive(Parser)]
struct Environment {
    #[arg(long, env = "POSTGRES_TEST_URL")]
    url: Option<String>,
}

async fn database(rows: &str) -> (PostgresFixture, PostgresDiagnosticsStore) {
    let url = Environment::parse_from(["spend-diagnostics-tests"])
        .url
        .map(SecretString::from);
    let statements = format!("{SCHEMA_SQL}\n{rows}");
    let fixture = PostgresFixture::provision_with_statements(url.as_ref(), vec![statements])
        .resolve()
        .await
        .unwrap();
    let manager = Manager::new(fixture.options.url.expose_secret().parse().unwrap(), NoTls);
    let pool = Pool::builder(manager).max_size(1).build().unwrap();
    let store = PostgresDiagnosticsStore {
        store: Arc::new(PostgresStore { pool: Some(pool) }),
    };
    (fixture, store)
}

fn midnight(year: i32, month: u32, day: u32) -> DateTime<Utc> {
    Utc.with_ymd_and_hms(year, month, day, 0, 0, 0).unwrap()
}

#[tokio::test]
async fn the_chart_queries_select_only_429_rows_in_the_utc_window() {
    let (_fixture, store) = database(ERROR_ROWS_SQL).await;
    let request = ChartRequest {
        start: midnight(2024, 1, 1),
        end: midnight(2024, 1, 2),
        model_group: "gpt-4",
    };
    let rows = store
        .deployment_exceptions(request.clone())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].api_base, "https://one");
    assert_eq!(rows[0].date, NaiveDate::from_ymd_opt(2024, 1, 1).unwrap());
    assert_eq!(rows[0].num_rate_limit_exceptions, 2);
    assert_eq!(rows[1].api_base, "https://two");
    assert_eq!(rows[1].num_rate_limit_exceptions, 2);
    let ungrouped = store.exceptions(request).await.unwrap().unwrap();
    assert_eq!(ungrouped.len(), 2);
    assert_eq!(ungrouped[0].num_rate_limit_exceptions, 2);
    assert_eq!(ungrouped[1].num_rate_limit_exceptions, 2);
}

#[tokio::test]
async fn the_chart_queries_answer_an_empty_list_for_a_range_without_rows() {
    let (_fixture, store) = database(ERROR_ROWS_SQL).await;
    let request = ChartRequest {
        start: midnight(2024, 1, 4),
        end: midnight(2024, 1, 5),
        model_group: "gpt-4",
    };
    let deployments = store
        .deployment_exceptions(request.clone())
        .await
        .unwrap()
        .expect("a connected query answers a list");
    assert!(deployments.is_empty());
    let exceptions = store
        .exceptions(request)
        .await
        .unwrap()
        .expect("a connected query answers a list");
    assert!(exceptions.is_empty());
}

#[tokio::test]
async fn the_end_user_report_counts_only_the_window_and_the_exact_key() {
    let (_fixture, store) = database(END_USER_ROWS_SQL).await;
    let rows = store
        .end_user_spend(EndUserSpendRequest {
            start: midnight(2024, 1, 1),
            end: midnight(2024, 1, 2),
            api_key: Some("sk-one"),
        })
        .await
        .unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].end_user, None);
    assert_eq!(rows[0].total_count, 1);
    assert_eq!(rows[0].total_spend, Some("4".parse::<Decimal>().unwrap()));
    assert_eq!(rows[1].end_user.as_deref(), Some("alice"));
    assert_eq!(rows[1].total_count, 2);
    assert_eq!(rows[1].total_spend, Some("3".parse::<Decimal>().unwrap()));
    let unrestricted = store
        .end_user_spend(EndUserSpendRequest {
            start: midnight(2024, 1, 1),
            end: midnight(2024, 1, 2),
            api_key: None,
        })
        .await
        .unwrap();
    assert_eq!(unrestricted.len(), 2);
    assert_eq!(unrestricted[0].end_user.as_deref(), Some("alice"));
    assert_eq!(
        unrestricted[0].total_spend,
        Some("13".parse::<Decimal>().unwrap())
    );
}

#[tokio::test]
async fn all_end_users_reads_each_distinct_value_once_including_null() {
    let (_fixture, store) = database(ALL_END_USERS_ROWS_SQL).await;
    let mut end_users = store.all_end_users().await.unwrap().unwrap();
    end_users.sort();
    assert_eq!(
        end_users,
        [None, Some("alice".to_owned()), Some("bob".to_owned())]
    );
}

#[tokio::test]
async fn a_team_reset_failure_keeps_the_key_write() {
    let (_fixture, store) = database(RESET_ROWS_SQL).await;
    store.reset_key_spends().await.unwrap();
    let client = store.store.session().await.unwrap();
    let key_spend: f64 = client
        .query_one(
            r#"SELECT SUM(spend) AS spend FROM "LiteLLM_VerificationToken""#,
            &[],
        )
        .await
        .unwrap()
        .get("spend");
    assert_eq!(key_spend.to_bits(), 0_u64);
    client
        .batch_execute(r#"DROP TABLE "LiteLLM_TeamTable""#)
        .await
        .unwrap();
    drop(client);
    let failure = store
        .reset_team_spends()
        .await
        .expect_err("the dropped team table makes the update fail");
    assert!(!failure.to_string().is_empty());
    let verify = store.store.session().await.unwrap();
    let remaining: f64 = verify
        .query_one(
            r#"SELECT SUM(spend) AS spend FROM "LiteLLM_VerificationToken""#,
            &[],
        )
        .await
        .unwrap()
        .get("spend");
    assert_eq!(remaining.to_bits(), 0_u64);
}

#[tokio::test]
async fn a_materialized_view_reads_as_materialized() {
    let (_fixture, store) = database(VIEW_ROWS_SQL).await;
    assert_eq!(
        store.monthly_global_spend_relkind().await.unwrap(),
        Some("m".to_owned())
    );
}

#[tokio::test]
async fn a_materialized_view_refresh_sees_a_new_spend_row() {
    let (fixture, store) = database(VIEW_ROWS_SQL).await;
    let environment = BTreeMap::from([(
        "DATABASE_URL".to_owned(),
        fixture.options.url.expose_secret().to_owned(),
    )]);
    let refresh = PostgresViewRefresh::from_settings(
        &DatabaseUrlSettings::default(),
        &environment,
        &SecretLookup::environment_only(),
    )
    .await
    .expect("the fixture URL resolves");
    let stale = store.store.session().await.unwrap();
    let before: i64 = stale
        .query_one(r#"SELECT COUNT(*) AS days FROM "MonthlyGlobalSpend""#, &[])
        .await
        .unwrap()
        .get("days");
    assert_eq!(before, 1);
    stale
        .batch_execute(
            r#"INSERT INTO "LiteLLM_SpendLogs" (request_id, api_key, spend, "startTime", end_user)
               VALUES ('r3', 'k', 4.0, '2024-01-02 09:00:00', 'carol')"#,
        )
        .await
        .unwrap();
    drop(stale);
    refresh.refresh_monthly_global_spend().await.unwrap();
    let refreshed = store.store.session().await.unwrap();
    let after: i64 = refreshed
        .query_one(r#"SELECT COUNT(*) AS days FROM "MonthlyGlobalSpend""#, &[])
        .await
        .unwrap()
        .get("days");
    assert_eq!(after, 2);
}

#[tokio::test]
async fn no_relation_reads_as_no_materialized_view() {
    let (_fixture, store) = database("").await;
    assert_eq!(store.monthly_global_spend_relkind().await.unwrap(), None);
}

#[tokio::test]
async fn a_plain_view_is_not_materialized() {
    let (_fixture, store) =
        database(r#"CREATE VIEW "MonthlyGlobalSpend" AS SELECT 1 AS spend"#).await;
    assert_eq!(
        store.monthly_global_spend_relkind().await.unwrap(),
        Some("v".to_owned())
    );
}

#[tokio::test]
async fn a_tiny_spend_reads_back_through_its_exponent() {
    let (_fixture, store) = database(
        r#"INSERT INTO "LiteLLM_SpendLogs" (request_id, api_key, spend, "startTime", end_user)
           VALUES ('r1', 'k', 0.0000015, '2024-01-01 10:00:00', 'alice')"#,
    )
    .await;
    let text: String = store
        .store
        .session()
        .await
        .unwrap()
        .query_one(
            r#"SELECT SUM(spend)::text AS total_spend FROM "LiteLLM_SpendLogs""#,
            &[],
        )
        .await
        .unwrap()
        .get("total_spend");
    assert!(text.contains('e'), "{text}");
    let rows = store
        .end_user_spend(EndUserSpendRequest {
            start: midnight(2024, 1, 1),
            end: midnight(2024, 1, 2),
            api_key: None,
        })
        .await
        .unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(
        rows[0].total_spend,
        Some(Decimal::from_scientific("1.5e-6").unwrap())
    );
}

fn spend_rows(count: u32) -> String {
    let mut rows = String::new();
    for index in 0_u32..count {
        writeln!(
            rows,
            r#"INSERT INTO "LiteLLM_SpendLogs" (request_id, api_key, spend, "startTime", end_user)
               VALUES ('r{index}', 'k', 1.0, '2024-01-01 10:00:00', 'user{index}');"#
        )
        .unwrap();
    }
    rows
}

#[tokio::test]
async fn the_end_user_report_keeps_the_top_hundred() {
    let (_fixture, store) = database(&spend_rows(101)).await;
    let report = store
        .end_user_spend(EndUserSpendRequest {
            start: midnight(2024, 1, 1),
            end: midnight(2024, 1, 2),
            api_key: None,
        })
        .await
        .unwrap();
    assert_eq!(report.len(), 100);
}
