use std::collections::BTreeMap;

use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_postgres_fixture::connection::PostgresFixture;
use betterlite_provider::identity::spend_proxy::ProxySelection;
use chrono::{TimeZone as _, Utc};
use clap::Parser;
use deadpool_postgres::{Manager, Pool};
use secrecy::{ExposeSecret as _, SecretString};
use tokio_postgres::NoTls;

use crate::spend::activity::aggregate::{model_reports, provider_spending};
use crate::spend::activity::rows::{ActivityRow, ModelActivityRow, ProviderSpendRow};
use crate::spend::activity::store::{
    ActivityScope, ActivityStore as _, ActivityWindow, PostgresActivityStore,
};

use super::support::{deployment_spec, live, text};

const SCHEMA_SQL: &str = r#"
CREATE TABLE "LiteLLM_SpendLogs" (
    request_id TEXT PRIMARY KEY,
    spend DOUBLE PRECISION NOT NULL DEFAULT 0.0,
    total_tokens INTEGER NOT NULL DEFAULT 0,
    "startTime" TIMESTAMP(3) NOT NULL,
    model_group TEXT,
    model_id TEXT,
    "user" TEXT
);
INSERT INTO "LiteLLM_SpendLogs" (request_id, spend, total_tokens, "startTime", model_group, model_id, "user") VALUES
    ('before', 100.0, 1, '2023-12-31 23:59:59', 'gpt', 'm1', 'u1'),
    ('start', 1.0, 5, '2024-01-01 00:00:00', 'gpt', 'm1', 'u1'),
    ('start-late', 2.0, 7, '2024-01-01 23:59:59', 'gpt', 'm1', 'u1'),
    ('empty-model', 8.0, 17, '2024-01-01 12:00:00', 'claude', '', 'u1'),
    ('null-model', 9.0, 19, '2024-01-01 13:00:00', NULL, NULL, 'u1'),
    ('end', 4.0, 11, '2024-01-02 23:59:59', 'claude', 'm2', 'u2'),
    ('null-group', 0.0, 13, '2024-01-02 00:00:00', NULL, 'm2', 'u1'),
    ('after', 200.0, 1, '2024-01-03 00:00:00', 'gpt', 'm1', 'u1');
"#;

#[derive(Parser)]
struct Environment {
    #[arg(long, env = "POSTGRES_TEST_URL")]
    url: Option<String>,
}

// a double sum below 1e-4 comes back from Postgres in exponent notation
const TINY_SPEND_SQL: &str = r#"
CREATE TABLE "LiteLLM_SpendLogs" (
    request_id TEXT PRIMARY KEY,
    spend DOUBLE PRECISION NOT NULL DEFAULT 0.0,
    total_tokens INTEGER NOT NULL DEFAULT 0,
    "startTime" TIMESTAMP(3) NOT NULL,
    model_group TEXT,
    model_id TEXT,
    "user" TEXT
);
INSERT INTO "LiteLLM_SpendLogs" (request_id, spend, total_tokens, "startTime", model_group, model_id, "user") VALUES
    ('tiny', 0.000007, 1, '2024-01-01 10:00:00', 'gpt', 'm1', 'u1');
"#;

async fn database_with(schema: &str) -> (PostgresFixture, PostgresActivityStore) {
    let url = Environment::parse_from(["activity-tests"])
        .url
        .map(SecretString::from);
    let fixture =
        PostgresFixture::provision_with_statements(url.as_ref(), vec![String::from(schema)])
            .resolve()
            .await
            .unwrap();
    let manager = Manager::new(fixture.options.url.expose_secret().parse().unwrap(), NoTls);
    let pool = Pool::builder(manager).max_size(1).build().unwrap();
    let store = PostgresActivityStore {
        store: PostgresStore { pool: Some(pool) },
    };
    (fixture, store)
}

async fn database() -> (PostgresFixture, PostgresActivityStore) {
    database_with(SCHEMA_SQL).await
}

fn window() -> ActivityWindow {
    ActivityWindow {
        start: Utc.with_ymd_and_hms(2024, 1, 1, 0, 0, 0).unwrap(),
        end: Utc.with_ymd_and_hms(2024, 1, 2, 0, 0, 0).unwrap(),
    }
}

fn daily(rows: &[ActivityRow]) -> BTreeMap<String, (i64, i64)> {
    rows.iter()
        .map(|row| {
            (
                row.date.format("%Y-%m-%d").to_string(),
                (row.api_requests, row.total_tokens),
            )
        })
        .collect()
}

fn model_daily(rows: &[ModelActivityRow]) -> BTreeMap<Option<String>, (i64, i64)> {
    let mut reports = model_reports(rows).unwrap();
    reports
        .drain(..)
        .map(|report| {
            (
                report.model,
                (report.sum_api_requests, report.sum_total_tokens),
            )
        })
        .collect()
}

fn spending_by_model(rows: &[ProviderSpendRow]) -> BTreeMap<String, String> {
    rows.iter()
        .map(|row| (row.model_id.clone(), row.spend.to_string()))
        .collect()
}

fn spending_by_provider(rows: &[ProviderSpendRow]) -> BTreeMap<String, String> {
    let deployments = live(
        ProxySelection::default(),
        vec![
            deployment_spec("m1", &[("model", text("openai/gpt-4o"))]),
            deployment_spec("m2", &[("model", text("anthropic/claude-3-5-sonnet"))]),
        ],
    );
    provider_spending(rows, Some(&deployments))
        .unwrap()
        .drain(..)
        .map(|entry| (entry.provider, entry.spend.to_string()))
        .collect()
}

#[tokio::test]
async fn activity_counts_and_sums_each_day_inside_the_inclusive_window() {
    let (_fixture, store) = database().await;
    let rows = store
        .activity(&ActivityScope::Global, &window())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        daily(&rows),
        BTreeMap::from([
            (String::from("2024-01-01"), (4, 48)),
            (String::from("2024-01-02"), (2, 24)),
        ])
    );
}

#[tokio::test]
async fn activity_for_an_internal_user_keeps_only_their_rows() {
    let (_fixture, store) = database().await;
    let rows = store
        .activity(&ActivityScope::User(String::from("u1")), &window())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        daily(&rows),
        BTreeMap::from([
            (String::from("2024-01-01"), (4, 48)),
            (String::from("2024-01-02"), (1, 13)),
        ])
    );
}

#[tokio::test]
async fn model_activity_keeps_the_null_model_group() {
    let (_fixture, store) = database().await;
    let rows = store
        .model_activity(&ActivityScope::Global, &window())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        model_daily(&rows),
        BTreeMap::from([
            (Some(String::from("gpt")), (2, 12)),
            (Some(String::from("claude")), (2, 28)),
            (None, (2, 32)),
        ])
    );
}

#[tokio::test]
async fn model_activity_for_an_internal_user_keeps_only_their_rows() {
    let (_fixture, store) = database().await;
    let rows = store
        .model_activity(&ActivityScope::User(String::from("u1")), &window())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        model_daily(&rows),
        BTreeMap::from([
            (Some(String::from("gpt")), (2, 12)),
            (Some(String::from("claude")), (1, 17)),
            (None, (2, 32)),
        ])
    );
}

#[tokio::test]
async fn provider_spend_groups_model_ids_and_skips_rows_without_one() {
    let (_fixture, store) = database().await;
    let rows = store
        .provider_spend(&ActivityScope::Global, &window())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        spending_by_model(&rows),
        BTreeMap::from([
            (String::from("m1"), String::from("3")),
            (String::from("m2"), String::from("4")),
        ])
    );
}

#[tokio::test]
async fn provider_spend_for_an_internal_user_keeps_only_their_rows() {
    let (_fixture, store) = database().await;
    let rows = store
        .provider_spend(&ActivityScope::User(String::from("u1")), &window())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        spending_by_model(&rows),
        BTreeMap::from([
            (String::from("m1"), String::from("3")),
            (String::from("m2"), String::from("0")),
        ])
    );
}

#[tokio::test]
async fn provider_attribution_maps_each_model_id_to_its_live_provider() {
    let (_fixture, store) = database().await;
    let rows = store
        .provider_spend(&ActivityScope::Global, &window())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        spending_by_provider(&rows),
        BTreeMap::from([
            (String::from("openai"), String::from("3")),
            (String::from("anthropic"), String::from("4")),
        ])
    );
}

#[tokio::test]
async fn provider_attribution_drops_a_deployment_the_catalog_no_longer_has() {
    let (_fixture, store) = database().await;
    let rows = store
        .provider_spend(&ActivityScope::Global, &window())
        .await
        .unwrap()
        .unwrap();
    let deployments = live(
        ProxySelection::default(),
        vec![deployment_spec("m1", &[("model", text("openai/gpt-4o"))])],
    );
    let spending: BTreeMap<String, String> = provider_spending(&rows, Some(&deployments))
        .unwrap()
        .drain(..)
        .map(|entry| (entry.provider, entry.spend.to_string()))
        .collect();
    assert_eq!(
        spending,
        BTreeMap::from([(String::from("openai"), String::from("3"))])
    );
}

#[tokio::test]
async fn a_tiny_provider_spend_sum_is_read_from_exponent_notation() {
    let (_fixture, store) = database_with(TINY_SPEND_SQL).await;
    let rows = store
        .provider_spend(&ActivityScope::Global, &window())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        spending_by_model(&rows),
        BTreeMap::from([(String::from("m1"), String::from("0.000007"))])
    );
}
