use std::sync::Arc;
use std::sync::atomic::Ordering;

use betterlite_config::sections::alert_settings::args::RawAlertingArgs;
use betterlite_config::sections::alert_settings::types::AlertType;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_postgres_fixture::connection::PostgresFixture;
use betterlite_postgres_fixture::sql::READ_SPEND_TABLES;
use clap::Parser;
use deadpool_postgres::{Manager, Pool};
use secrecy::{ExposeSecret as _, SecretString};
use tokio_postgres::NoTls;

use super::super::jobs::SpendReportTarget;
use super::support::{
    START_SECONDS, assert_mentions, clock_at, logging, logging_at, queued, update,
};
use crate::alerting::spend_report_jobs::SpendJobTarget as _;
use crate::proxy_logging::state::ProxyLogging;

const SPEND_LOG_TABLES: &str = r#"
CREATE TABLE "LiteLLM_SpendLogs" (
    request_id TEXT PRIMARY KEY,
    spend DOUBLE PRECISION NOT NULL DEFAULT 0,
    "startTime" TIMESTAMP(3) NOT NULL,
    team_id TEXT,
    request_tags JSONB
);
CREATE TABLE "LiteLLM_TeamTable" (
    team_id TEXT PRIMARY KEY,
    team_alias TEXT
);
"#;

// today's spend: the session runs in UTC like the container, so now() falls inside both report windows
const TODAY_SPEND: &str = r#"
INSERT INTO "LiteLLM_TeamTable" (team_id, team_alias) VALUES ('t1', 'research');
INSERT INTO "LiteLLM_SpendLogs" (request_id, spend, "startTime", team_id, request_tags) VALUES
    ('r1', 12.5, now() AT TIME ZONE 'UTC', 't1', '["batch"]');
INSERT INTO "LiteLLM_DailyUserSpend" (user_id, date, spend, api_requests) VALUES
    ('user-1', to_char(now() AT TIME ZONE 'UTC', 'YYYY-MM-DD'), 30.0, 1);
"#;

#[derive(Parser)]
struct Environment {
    #[arg(long, env = "POSTGRES_TEST_URL")]
    url: Option<String>,
}

async fn database() -> (PostgresFixture, Pool) {
    let url = Environment::parse_from(["alerting-callback-tests"])
        .url
        .map(SecretString::from);
    let statements = vec![SPEND_LOG_TABLES.to_owned(), READ_SPEND_TABLES.to_owned()];
    let fixture = PostgresFixture::provision_with_statements(url.as_ref(), statements)
        .resolve()
        .await
        .unwrap();
    let manager = Manager::new(fixture.options.url.expose_secret().parse().unwrap(), NoTls);
    let pool = Pool::builder(manager).max_size(1).build().unwrap();
    let client = pool.get().await.unwrap();
    client.batch_execute(TODAY_SPEND).await.unwrap();
    drop(client);
    (fixture, pool)
}

// general_settings.alerting_args with a $25 daily spend threshold per user, as config.yaml or /config/update gives it
fn threshold_args() -> RawAlertingArgs {
    serde_saphyr::from_str("daily_spend_per_user_threshold: 25").unwrap()
}

fn target(logging: &Arc<ProxyLogging>, pool: &Pool) -> SpendReportTarget {
    SpendReportTarget {
        logging: Arc::clone(logging),
        db: Some(Arc::new(PostgresStore {
            pool: Some(pool.clone()),
        })),
    }
}

#[tokio::test]
async fn weekly_spend_report_sends_the_database_spend_for_the_time_range() {
    let (fixture, pool) = database().await;
    let logging = logging(vec![AlertType::SpendReports]);
    target(&logging, &pool).weekly_spend_report("3d").await;
    let sent = queued(&logging);
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].0, AlertType::SpendReports);
    assert_mentions(
        &sent[0].1,
        &[
            "(3 days)",
            "Team: `research` | Spend: `$12.5`",
            "Tag: `batch`",
        ],
    );
    pool.close();
    fixture.close_async().await.unwrap();
}

#[tokio::test]
async fn monthly_spend_report_sends_the_database_spend_for_the_month() {
    let (fixture, pool) = database().await;
    let logging = logging(vec![AlertType::SpendReports]);
    target(&logging, &pool).monthly_spend_report().await;
    let sent = queued(&logging);
    assert_eq!(sent.len(), 1);
    assert_mentions(
        &sent[0].1,
        &["Monthly Spend Report", "Team: `research` | Spend: `$12.5`"],
    );
    pool.close();
    fixture.close_async().await.unwrap();
}

#[tokio::test]
async fn spend_reports_follow_the_alert_types_current_at_each_run() {
    let (fixture, pool) = database().await;
    let seconds = clock_at(START_SECONDS);
    let logging = logging_at(vec![AlertType::OutageAlerts], &[], &seconds);
    let target = target(&logging, &pool);
    target.weekly_spend_report("1d").await;
    assert!(queued(&logging).is_empty());
    update(&logging, vec![AlertType::SpendReports], None);
    target.weekly_spend_report("1d").await;
    assert_eq!(queued(&logging).len(), 1);
    seconds.store(87_401.0_f64.to_bits(), Ordering::SeqCst);
    update(&logging, vec![AlertType::OutageAlerts], None);
    target.weekly_spend_report("1d").await;
    assert_eq!(queued(&logging).len(), 1);
    pool.close();
    fixture.close_async().await.unwrap();
}

#[tokio::test]
async fn user_spend_alerts_follow_the_alerting_args_current_at_each_run() {
    let (fixture, pool) = database().await;
    let logging = logging(vec![AlertType::UserSpendThresholds]);
    let target = target(&logging, &pool);
    target.user_spend_alerts(true).await;
    assert!(queued(&logging).is_empty());
    update(
        &logging,
        vec![AlertType::UserSpendThresholds],
        Some(threshold_args()),
    );
    target.user_spend_alerts(true).await;
    let sent = queued(&logging);
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].0, AlertType::UserSpendThresholds);
    assert_mentions(
        &sent[0].1,
        &["User Daily Spend Threshold Crossed", "User: `user-1`"],
    );
    pool.close();
    fixture.close_async().await.unwrap();
}

#[tokio::test]
async fn hours_in_a_day_sets_the_monthly_and_user_spend_marker_ttls() {
    let (fixture, pool) = database().await;
    let seconds = clock_at(START_SECONDS);
    let logging = logging_at(vec![], &[("HOURS_IN_A_DAY", "1")], &seconds);
    let alert_types = vec![AlertType::SpendReports, AlertType::UserSpendThresholds];
    update(&logging, alert_types, Some(threshold_args()));
    let target = target(&logging, &pool);
    target.monthly_spend_report().await;
    target.user_spend_alerts(true).await;
    assert_eq!(queued(&logging).len(), 2);
    seconds.store(4_601.0_f64.to_bits(), Ordering::SeqCst);
    target.monthly_spend_report().await;
    target.user_spend_alerts(true).await;
    assert_eq!(queued(&logging).len(), 3);
    seconds.store(109_001.0_f64.to_bits(), Ordering::SeqCst);
    target.monthly_spend_report().await;
    let sent = queued(&logging);
    assert_eq!(sent.len(), 4);
    assert_mentions(&sent[3].1, &["Monthly Spend Report"]);
    pool.close();
    fixture.close_async().await.unwrap();
}

#[tokio::test]
async fn user_spend_alerts_do_nothing_without_a_database() {
    let logging = logging(vec![AlertType::UserSpendThresholds]);
    update(
        &logging,
        vec![AlertType::UserSpendThresholds],
        Some(threshold_args()),
    );
    let target = SpendReportTarget {
        logging: Arc::clone(&logging),
        db: None,
    };
    target.user_spend_alerts(true).await;
    assert!(queued(&logging).is_empty());
}

#[tokio::test]
async fn spend_reports_without_a_database_send_nothing() {
    let logging = logging(vec![AlertType::SpendReports]);
    let target = SpendReportTarget {
        logging: Arc::clone(&logging),
        db: None,
    };
    target.weekly_spend_report("7d").await;
    target.monthly_spend_report().await;
    assert!(queued(&logging).is_empty());
}
