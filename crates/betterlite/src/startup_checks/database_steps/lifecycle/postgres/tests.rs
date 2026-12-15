#![cfg(test)]

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use betterlite_db::database_replica::availability::Availability;
use betterlite_db::database_views::contracts::{SupportsExecuteRaw as _, SupportsRawQueries as _};
use betterlite_db::db_lifecycle::LifecycleDatabase as _;
use betterlite_db::db_lifecycle::health::HealthTarget as _;
use betterlite_db::db_lifecycle::views::ViewCatalog as _;
use betterlite_db::postgres_store::errors::DbError;
use betterlite_db::postgres_store::session::PostgresStore;
use tokio::time::{Instant, timeout};

use super::PostgresLifecycle;
use crate::startup_checks::database_steps::lifecycle::LifecycleDatabaseError;
use crate::startup_checks::database_steps::tests::ConfigDatabase;

fn lifecycle_without_pool() -> PostgresLifecycle {
    PostgresLifecycle {
        store: Arc::new(PostgresStore { pool: None }),
        availability: Arc::new(Availability::default()),
    }
}

fn lifecycle(database: &ConfigDatabase) -> PostgresLifecycle {
    PostgresLifecycle {
        store: Arc::clone(&database.handle.store),
        availability: Arc::clone(&database.handle.availability),
    }
}

#[tokio::test]
async fn lifecycle_value_does_not_hide_missing_pool() {
    let target = lifecycle_without_pool();
    let error = target.spend_logs_row_count().await.unwrap_err();
    assert!(matches!(
        error,
        LifecycleDatabaseError::Database {
            source: DbError::NoDbConnected
        }
    ));
}

#[tokio::test]
async fn writer_is_read_only_reports_missing_pool() {
    let target = lifecycle_without_pool();
    let error = target.writer_is_read_only().await.unwrap_err();
    assert!(matches!(
        error,
        LifecycleDatabaseError::Database {
            source: DbError::NoDbConnected
        }
    ));
}

#[tokio::test(start_paused = true)]
async fn probe_tracks_the_shared_writer() {
    let database = lifecycle_without_pool();
    let target = database.probe_target();
    assert!(Arc::ptr_eq(&target.store, &database.store));
    assert_eq!(target.generation(), 0);
    assert!(!target.writer_unavailable());
    database
        .availability
        .writer_unavailable
        .store(true, Ordering::Relaxed);
    assert!(target.writer_unavailable());
    let start = Instant::now();
    timeout(
        Duration::from_secs(1),
        target.wait_for_replacement(Duration::from_secs(5)),
    )
    .await
    .unwrap();
    assert_eq!(start.elapsed(), Duration::ZERO);
    assert!(matches!(
        target.probe().await,
        Err(LifecycleDatabaseError::Database {
            source: DbError::NoDbConnected
        })
    ));
}

#[tokio::test]
async fn closed_writer_propagates_pool_failure() {
    let database = ConfigDatabase::open(Vec::new()).await;
    let target = lifecycle(&database);
    database.close().await;
    assert!(matches!(
        target.probe().await,
        Err(LifecycleDatabaseError::Database {
            source: DbError::Pool { .. }
        })
    ));
}

#[tokio::test]
async fn absent_spend_table_preserves_sqlstate() {
    let database = ConfigDatabase::open(Vec::new()).await;
    let target = lifecycle(&database);
    let error = target.spend_logs_row_count().await.unwrap_err();
    let LifecycleDatabaseError::Database {
        source: DbError::SqlState { code, .. },
    } = error
    else {
        panic!("expected a database query error");
    };
    assert_eq!(code.code(), "42P01");
    database.close().await;
}

#[tokio::test]
async fn existing_views_returns_only_expected_view_names() {
    let statements = vec![
        String::from("CREATE VIEW expected_view AS SELECT 1 AS id"),
        String::from("CREATE VIEW unexpected_view AS SELECT 1 AS id"),
    ];
    let database = ConfigDatabase::open(statements).await;
    let target = lifecycle(&database);
    let views = target
        .existing_views("public", &["expected_view"])
        .await
        .unwrap();
    assert_eq!(views, vec![String::from("expected_view")]);
    let other = target
        .existing_views("other", &["expected_view"])
        .await
        .unwrap();
    assert!(other.is_empty());
    database.close().await;
}

#[tokio::test]
async fn spend_logs_row_count_matches_the_postgres_estimate() {
    let database = ConfigDatabase::open(Vec::new()).await;
    let target = lifecycle(&database);
    target
        .execute_raw(
            r#"CREATE TABLE "LiteLLM_SpendLogs" (id BIGINT);
        INSERT INTO "LiteLLM_SpendLogs" VALUES (1), (2), (3), (4), (5);
        ANALYZE "LiteLLM_SpendLogs""#,
        )
        .await
        .unwrap();
    assert_eq!(target.spend_logs_row_count().await.unwrap(), Some(5));
    database.close().await;
}

#[tokio::test]
async fn raw_query_returns_bigint_columns_and_nulls() {
    let database = ConfigDatabase::open(Vec::new()).await;
    let rows = lifecycle(&database)
        .query_raw("SELECT 42::BIGINT AS answer, NULL::BIGINT AS missing")
        .await
        .unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].columns.get("answer"), Some(&Some(42)));
    assert_eq!(rows[0].columns.get("missing"), Some(&None));
    database.close().await;
}

#[tokio::test]
async fn gate_table_presence_tracks_table_creation() {
    let database = ConfigDatabase::open(Vec::new()).await;
    let target = lifecycle(&database);
    assert!(!target.gate_table_present().await.unwrap());
    target
        .execute_raw(r#"CREATE TABLE "LiteLLM_SpendLogs" (id BIGINT)"#)
        .await
        .unwrap();
    assert!(target.gate_table_present().await.unwrap());
    database.close().await;
}
