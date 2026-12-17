#![cfg(test)]

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;
use tokio_util::sync::CancellationToken;

use crate::startup_checks::database_steps::lifecycle::{
    DatabaseLifecycle, ProbeGeneration, ServingPools, start,
};
use crate::startup_checks::database_steps::tests::{
    lifecycle_inputs, load_config, stalled_handle, stalled_pool, unreachable_pool,
};
use betterlite_db::auth_reconnect::engine::{EngineState, ReconnectEngine as _};
use betterlite_db::database_refresh::handle::PoolHandle as _;
use betterlite_db::database_refresh::native_recreate::NativePoolRecreate as _;
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::database_views::contracts::{SupportsExecuteRaw as _, SupportsRawQueries as _};
use betterlite_db::database_views::definitions::RUNTIME_VIEWS;
use betterlite_db::database_views::runtime::{create_missing_views, create_view_tolerating_race};
use betterlite_db::db_lifecycle::LifecycleDatabase as _;
use betterlite_db::db_lifecycle::health::HealthTarget as _;
use betterlite_db::db_lifecycle::read_only::ReconnectControl as _;
use betterlite_db::db_lifecycle::views::ViewCatalog as _;
use betterlite_db::postgres_store::errors::DbError;
use betterlite_db::postgres_store::session::PostgresStore;
use secrecy::SecretString;
use tokio::task::yield_now;
use tokio::time::{Instant, timeout};

use super::PostgresLifecycle;
use crate::startup_checks::database_steps::lifecycle::LifecycleDatabaseError;
use crate::startup_checks::database_steps::tests::ConfigDatabase;

fn lifecycle_without_pool() -> PostgresLifecycle {
    PostgresLifecycle {
        reader: None,
        generation: None,
        cancel: CancellationToken::new(),
        reader_generation: None,
        reader_refresh: None,
        probe_timeout: Duration::from_secs(5),
        store: Arc::new(PostgresStore { pool: None }),
        availability: Arc::new(Availability::default()),
        serving_pool: unreachable_pool(),
    }
}

fn lifecycle(database: &ConfigDatabase) -> PostgresLifecycle {
    PostgresLifecycle {
        reader: None,
        generation: None,
        cancel: CancellationToken::new(),
        reader_generation: None,
        reader_refresh: None,
        probe_timeout: Duration::from_secs(5),
        store: Arc::clone(&database.handle.store),
        availability: Arc::clone(&database.handle.availability),
        serving_pool: Arc::clone(&database.serving),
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
    let started = Instant::now();
    timeout(
        Duration::from_secs(1),
        target.wait_for_replacement(Duration::from_secs(5)),
    )
    .await
    .unwrap();
    assert_eq!(started.elapsed(), Duration::ZERO);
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
    let LifecycleDatabaseError::MissingRelation(source) = &error else {
        panic!("missing relation lost its classification");
    };
    assert_eq!(source.driver.code().unwrap().code(), "42P01");
    assert_eq!(error.to_string(), "relation does not exist (42P01)");
    assert!(!format!("{error:?}").contains("LiteLLM_SpendLogs"));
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

#[tokio::test]
async fn creates_missing_spend_view_and_accepts_a_concurrent_creator() {
    let mut statements = vec![String::from(
        r#"CREATE TABLE "LiteLLM_SpendLogs" ("startTime" timestamp, spend numeric)"#,
    )];
    statements.extend(
        RUNTIME_VIEWS
            .iter()
            .filter(|view| view.name != "MonthlyGlobalSpend")
            .map(|view| format!(r#"CREATE VIEW "{}" AS SELECT 1 AS id"#, view.name)),
    );
    let database = ConfigDatabase::open(statements).await;
    let target = lifecycle(&database);
    create_missing_views(&target).await.unwrap();
    let names = target
        .existing_views("public", &["MonthlyGlobalSpend"])
        .await
        .unwrap();
    assert_eq!(names, ["MonthlyGlobalSpend"]);
    let ddl = r#"CREATE VIEW "MonthlyGlobalSpend" AS SELECT 1 AS id"#;
    let duplicate = target.execute_raw(ddl).await.unwrap_err();
    let LifecycleDatabaseError::DuplicateRelation(source) = &duplicate else {
        panic!("expected duplicate relation");
    };
    assert_eq!(source.driver.code().unwrap().code(), "42P07");
    assert!(!format!("{duplicate:?}").contains("MonthlyGlobalSpend"));
    assert!(!duplicate.to_string().contains("MonthlyGlobalSpend"));
    create_view_tolerating_race(&target, "MonthlyGlobalSpend", ddl)
        .await
        .unwrap();
    database.close().await;
}

#[tokio::test]
async fn routes_probes_to_the_reader_until_degraded() {
    let database = ConfigDatabase::open(Vec::new()).await;
    let mut target = lifecycle_without_pool();
    target.reader = Some(Arc::clone(&database.handle.store));
    target.probe_target().probe().await.unwrap();
    target.writer_is_read_only().await.unwrap_err();
    target
        .availability
        .reader_unavailable
        .store(true, Ordering::Relaxed);
    target.probe_target().probe().await.unwrap_err();
    database.close().await;
}

#[tokio::test(start_paused = true)]
async fn watchdog_probes_keep_the_ten_second_timeout() {
    let handle = stalled_handle();
    let config = load_config(
        "",
        &[("PRISMA_HEALTH_WATCHDOG_PROBE_TIMEOUT_SECONDS", "10")],
    );
    let mut inputs = lifecycle_inputs();
    inputs.health_check_disabled = true;
    let pool = stalled_pool();
    let pools = ServingPools {
        writer: &pool,
        reader: None,
    };
    let (active, failure) = start(&config, inputs, &handle, pools, None).await;
    assert!(failure.is_none());
    let watchdog = &active.watchdog.database;
    assert_eq!(watchdog.probe_timeout, Duration::from_secs(10));
    let routed = watchdog.probe_target();
    yield_now().await;
    let six_seconds = Duration::from_secs(6);
    timeout(six_seconds, routed.probe()).await.unwrap_err();
    timeout(six_seconds, watchdog.writer_is_read_only())
        .await
        .unwrap_err();
    assert!(matches!(
        active.views.database.probe().await,
        Err(LifecycleDatabaseError::Timeout)
    ));
    active.stop().await;
}

#[tokio::test]
async fn duplicate_object_retains_its_distinct_code() {
    let database = ConfigDatabase::open(Vec::new()).await;
    let error = lifecycle(&database)
        .execute_raw(
            "DO $$ BEGIN RAISE EXCEPTION 'sensitive diagnostic' USING ERRCODE = '42710'; END $$",
        )
        .await
        .unwrap_err();
    assert!(!format!("{error:?}").contains("sensitive diagnostic"));
    let LifecycleDatabaseError::DuplicateRelation(source) = error else {
        panic!("expected a duplicate object");
    };
    assert_eq!(source.driver.code().unwrap().code(), "42710");
    database.close().await;
}

#[tokio::test]
async fn reconnect_observations_follow_the_reader_and_writer_flags() {
    let database = ConfigDatabase::open(Vec::new()).await;
    let mut target = lifecycle_without_pool();
    target.reader = Some(Arc::clone(&database.handle.store));
    target
        .availability
        .writer_unavailable
        .store(true, Ordering::SeqCst);
    assert_eq!(target.engine_state(), EngineState::Unknown);
    let writer = target.writer();
    assert!(!writer.connected);
    assert!(Arc::ptr_eq(&target.store, &writer.handle.unwrap()));
    let reader = target.read_target();
    assert!(reader.connected);
    assert!(Arc::ptr_eq(&database.handle.store, &reader.handle.unwrap()));
    target
        .availability
        .reader_unavailable
        .store(true, Ordering::SeqCst);
    let fallback = target.read_target();
    assert!(!fallback.connected);
    assert!(Arc::ptr_eq(&target.store, &fallback.handle.unwrap()));
    let url = SecretString::from("postgres://localhost/writer");
    assert!(!target.recreate(&url, Some(1)).await.unwrap());
    database.close().await;
}

#[tokio::test]
async fn recreation_retries_reader_and_falls_back_when_it_breaks() {
    let writer = ConfigDatabase::open(Vec::new()).await;
    let reader = ConfigDatabase::open(Vec::new()).await;
    let mut target = lifecycle(&writer);
    target.reader = Some(Arc::clone(&reader.handle.store));
    let failed = &target.availability.reader_unavailable;
    failed.store(true, Ordering::SeqCst);
    let url = SecretString::from("postgres://localhost/writer");
    assert!(target.recreate(&url, Some(0)).await.unwrap());
    assert!(!failed.load(Ordering::SeqCst));
    assert!(Arc::ptr_eq(
        &target.probe_target().store,
        &reader.handle.store
    ));
    reader.close().await;
    assert!(target.recreate(&url, Some(1)).await.unwrap());
    assert!(failed.load(Ordering::SeqCst));
    assert!(Arc::ptr_eq(
        &target.probe_target().store,
        &writer.handle.store
    ));
    writer.close().await;
}

#[tokio::test]
async fn stale_recovery_does_not_evict_a_healthy_writer() {
    let database = ConfigDatabase::open(Vec::new()).await;
    let target = lifecycle(&database);
    let pool = target.store.pool.as_ref().unwrap();
    drop(pool.get().await.unwrap());
    assert_eq!(pool.status().size, 1);
    assert!(!target.repair_writer(Some(1)).await.unwrap());
    assert_eq!(pool.status().size, 1);
    assert!(target.repair_writer(Some(0)).await.unwrap());
    database.close().await;
}

fn serving_generation(target: &PostgresLifecycle) -> &dyn ProbeGeneration {
    target
        .generation
        .as_deref()
        .expect("the health target exposes the serving pool generation")
}

async fn force_recreate_and_check_generation(
    active: &DatabaseLifecycle,
    target: &PostgresLifecycle,
    database: &ConfigDatabase,
) {
    assert!(
        active
            .watchdog
            .reconnect
            .force_recreate("health-target", None)
            .await
    );
    assert_eq!(target.generation(), 1);
    let service = serving_generation(target);
    let observation = service.snapshot();
    assert_eq!(observation.generation, 1);
    assert!(observation.connected);
    assert!(database.serving.is_connected());
    assert!(Arc::ptr_eq(
        &observation.handle.expect("the serving pool handle"),
        &database.serving
    ));
    assert!(service.recovery_pool(Some(0)).is_none());
    assert!(service.recovery_pool(Some(1)).is_some());
}

async fn assert_blocked_settle(target: &PostgresLifecycle, database: &ConfigDatabase) {
    let settle = Duration::from_millis(200);
    let hold = database
        .serving
        .acquire_recreate_gate(None)
        .await
        .expect("the recreate gate is free");
    let blocked_started = Instant::now();
    target.wait_for_replacement(settle).await;
    let waited = blocked_started.elapsed();
    assert!(waited >= settle, "{waited:?}");
    assert!(waited < settle.saturating_add(Duration::from_secs(2)));
    drop(hold);
}

#[tokio::test]
async fn serving_pool_generation_reaches_the_health_target() {
    let database = ConfigDatabase::open(Vec::new()).await;
    let config = load_config("", &[("PRISMA_HEALTH_WATCHDOG_ENABLED", "false")]);
    let mut inputs = lifecycle_inputs();
    inputs.health_check_disabled = true;
    let url = Some(SecretString::from("postgres://localhost/writer"));
    let pools = ServingPools {
        writer: &database.serving,
        reader: None,
    };
    let (active, failure) = start(&config, inputs, &database.handle, pools, url).await;
    assert!(failure.is_none());
    let target = active.watchdog.database.clone();
    let service = serving_generation(&target);
    assert_eq!(target.generation(), 0);
    assert!(!service.snapshot().connected);
    assert!(!database.serving.is_connected());
    assert!(service.recovery_pool(Some(0)).is_some());
    assert!(service.recovery_pool(Some(1)).is_none());
    let started = Instant::now();
    target.wait_for_replacement(Duration::from_secs(5)).await;
    assert!(started.elapsed() < Duration::from_millis(100));
    force_recreate_and_check_generation(&active, &target, &database).await;
    assert_blocked_settle(&target, &database).await;
    active.stop().await;
    drop(target);
    drop(active);
    database.close().await;
}
