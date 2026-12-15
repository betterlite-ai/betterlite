use std::sync::Arc;
use std::time::Duration;

use betterlite_db::database_replica::availability::Availability;
use betterlite_db::db_lifecycle::LifecycleDatabase as _;
use betterlite_db::postgres_store::errors::DbError;
use betterlite_db::postgres_store::session::PostgresStore;

use super::PostgresLifecycle;
use crate::startup_checks::database_steps::lifecycle::LifecycleDatabaseError;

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
