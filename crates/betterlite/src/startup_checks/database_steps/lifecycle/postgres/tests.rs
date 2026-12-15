use std::sync::Arc;
use std::time::Duration;

use betterlite_db::database_replica::availability::Availability;
use betterlite_db::database_views::contracts::SupportsRawQueries as _;
use betterlite_db::db_lifecycle::LifecycleDatabase as _;
use betterlite_db::db_lifecycle::views::ViewCatalog as _;
use betterlite_db::postgres_store::errors::DbError;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_postgres_fixture::connection::PostgresFixture;
use clap::Parser;
use deadpool_postgres::{Manager, Pool};
use secrecy::{ExposeSecret as _, SecretString};
use tokio::task::yield_now;
use tokio_postgres::NoTls;

use super::PostgresLifecycle;
use crate::startup_checks::database_steps::lifecycle::LifecycleDatabaseError;

#[derive(Parser)]
struct Environment {
    #[arg(long, env = "POSTGRES_TEST_URL")]
    url: Option<String>,
}

fn configured_url() -> Option<SecretString> {
    Environment::parse_from(["postgres-lifecycle-tests"])
        .url
        .map(SecretString::from)
}

fn lifecycle_without_pool() -> PostgresLifecycle {
    PostgresLifecycle {
        store: Arc::new(PostgresStore { pool: None }),
        availability: Arc::new(Availability::default()),
    }
}

#[tokio::test]
async fn lifecycle_value_does_not_hide_missing_pool() {
    let lifecycle = lifecycle_without_pool();
    let outcome = tokio::time::timeout(Duration::from_secs(1), lifecycle.spend_logs_row_count())
        .await
        .expect("the lifecycle query must finish");
    let error = outcome.expect_err("a missing pool must fail the lifecycle query");
    assert!(matches!(
        error,
        LifecycleDatabaseError::Database {
            source: DbError::NoDbConnected
        }
    ));
}

#[tokio::test]
async fn writer_is_read_only_reports_missing_pool() {
    let lifecycle = lifecycle_without_pool();
    let outcome = tokio::time::timeout(Duration::from_secs(1), lifecycle.writer_is_read_only())
        .await
        .expect("the writer probe must finish");
    let error = outcome.expect_err("a missing pool must fail the writer probe");
    assert!(matches!(
        error,
        LifecycleDatabaseError::Database {
            source: DbError::NoDbConnected
        }
    ));
}

#[tokio::test]
async fn existing_views_returns_only_expected_view_names() {
    let configured = configured_url();
    let statements = vec![
        String::from("CREATE VIEW expected_view AS SELECT 1"),
        String::from("CREATE VIEW unexpected_view AS SELECT 1"),
    ];
    let mut provision = PostgresFixture::provision_with_statements(configured.as_ref(), statements);
    let fixture = provision.resolve().await.unwrap();
    let config = fixture.options.url.expose_secret().parse().unwrap();
    let pool = Pool::builder(Manager::new(config, NoTls))
        .max_size(1)
        .build()
        .unwrap();
    let lifecycle = PostgresLifecycle {
        store: Arc::new(PostgresStore {
            pool: Some(pool.clone()),
        }),
        availability: Arc::new(Availability::default()),
    };

    let views = lifecycle
        .existing_views("public", &["expected_view"])
        .await
        .unwrap();

    assert_eq!(views, vec![String::from("expected_view")]);
    drop(lifecycle);
    pool.close();
    yield_now().await;
    fixture.close_async().await.unwrap();
}

#[tokio::test]
async fn spend_logs_row_count_matches_the_postgres_estimate() {
    let configured = configured_url();
    let mut provision = PostgresFixture::provision_with_statements(configured.as_ref(), Vec::new());
    let fixture = provision.resolve().await.unwrap();
    let config = fixture.options.url.expose_secret().parse().unwrap();
    let pool = Pool::builder(Manager::new(config, NoTls))
        .max_size(1)
        .build()
        .unwrap();
    let lifecycle = PostgresLifecycle {
        store: Arc::new(PostgresStore {
            pool: Some(pool.clone()),
        }),
        availability: Arc::new(Availability::default()),
    };

    let session = lifecycle.store.session().await.unwrap();
    session
        .batch_execute(
            "DROP TABLE IF EXISTS \"LiteLLM_SpendLogs\"; CREATE TABLE \"LiteLLM_SpendLogs\" (id BIGINT); INSERT INTO \"LiteLLM_SpendLogs\" VALUES (1), (2), (3), (4), (5); ANALYZE \"LiteLLM_SpendLogs\"",
        )
        .await
        .unwrap();
    drop(session);

    let raw = lifecycle
        .query_raw("SELECT reltuples::BIGINT AS reltuples FROM pg_class WHERE oid = '\"LiteLLM_SpendLogs\"'::regclass")
        .await
        .unwrap();
    let expected = raw
        .first()
        .and_then(|row| row.columns.get("reltuples"))
        .copied()
        .flatten();
    assert_eq!(expected, Some(5));
    assert_eq!(lifecycle.spend_logs_row_count().await.unwrap(), expected);

    drop(lifecycle);
    pool.close();
    yield_now().await;
    fixture.close_async().await.unwrap();
}

#[tokio::test]
async fn raw_query_returns_bigint_columns_and_nulls() {
    let configured = configured_url();
    let mut provision = PostgresFixture::provision_with_statements(configured.as_ref(), Vec::new());
    let fixture = provision.resolve().await.unwrap();
    let config = fixture.options.url.expose_secret().parse().unwrap();
    let pool = Pool::builder(Manager::new(config, NoTls))
        .max_size(1)
        .build()
        .unwrap();
    let lifecycle = PostgresLifecycle {
        store: Arc::new(PostgresStore {
            pool: Some(pool.clone()),
        }),
        availability: Arc::new(Availability::default()),
    };

    let rows = lifecycle
        .query_raw("SELECT 42::BIGINT AS answer, NULL::BIGINT AS missing")
        .await
        .unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].columns.get("answer"), Some(&Some(42)));
    assert_eq!(rows[0].columns.get("missing"), Some(&None));

    drop(lifecycle);
    pool.close();
    yield_now().await;
    fixture.close_async().await.unwrap();
}

#[tokio::test]
async fn gate_table_presence_tracks_table_creation() {
    let configured = configured_url();
    let mut provision = PostgresFixture::provision_with_statements(configured.as_ref(), Vec::new());
    let fixture = provision.resolve().await.unwrap();
    let config = fixture.options.url.expose_secret().parse().unwrap();
    let pool = Pool::builder(Manager::new(config, NoTls))
        .max_size(1)
        .build()
        .unwrap();
    let lifecycle = PostgresLifecycle {
        store: Arc::new(PostgresStore {
            pool: Some(pool.clone()),
        }),
        availability: Arc::new(Availability::default()),
    };

    let session = lifecycle.store.session().await.unwrap();
    session
        .batch_execute("DROP TABLE IF EXISTS \"LiteLLM_SpendLogs\"")
        .await
        .unwrap();
    assert!(!lifecycle.gate_table_present().await.unwrap());
    session
        .batch_execute("CREATE TABLE \"LiteLLM_SpendLogs\" (id BIGINT)")
        .await
        .unwrap();
    assert!(lifecycle.gate_table_present().await.unwrap());

    drop(session);
    drop(lifecycle);
    pool.close();
    yield_now().await;
    fixture.close_async().await.unwrap();
}
