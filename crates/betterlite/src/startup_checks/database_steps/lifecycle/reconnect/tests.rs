#![cfg(test)]

use crate::startup_checks::database_steps::lifecycle::postgres::PostgresLifecycle;
use betterlite_db::auth_reconnect::clock::SystemClock;
use betterlite_db::auth_reconnect::lock::TokioLock;
use betterlite_db::auth_reconnect::policy::AuthReconnect;
use betterlite_db::auth_reconnect::probe::writer_is_read_only;
use betterlite_db::auth_reconnect::request::ReconnectHistory;
use betterlite_db::auth_reconnect::settings::ReconnectSettings;
use betterlite_db::postgres_store::session::PostgresStore;
use deadpool_postgres::Client;
use secrecy::SecretString;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;
use std::time::Instant;
use tokio_util::sync::CancellationToken;

use betterlite_db::db_lifecycle::ProxyStateSink as _;
use betterlite_db::db_lifecycle::read_only::ReconnectControl as _;

use super::PostgresReconnect;
use crate::proxy_state::{ProxyState, ProxyStateVariable};
use crate::startup_checks::database_steps::tests::ConfigDatabase;

#[tokio::test]
async fn reconnect_and_force_recreate_succeed_with_a_writable_database() {
    let database = ConfigDatabase::open(Vec::new()).await;
    let reconnect = recovery(&database, ReconnectHistory::default());
    let session = database.handle.store.session().await.unwrap();
    session
        .batch_execute("SET default_transaction_read_only = on")
        .await
        .unwrap();
    let poisoned = backend_pid(&session).await;
    drop(session);
    let pool = database.handle.store.pool.as_ref().unwrap();
    assert!(writer_is_read_only(pool).await.unwrap());
    let unavailable = &database.handle.availability.writer_unavailable;
    unavailable.store(true, Ordering::Relaxed);
    assert!(reconnect.reconnect("probe", None).await);
    assert!(!unavailable.load(Ordering::Relaxed));
    assert!(!writer_is_read_only(pool).await.unwrap());
    let fresh = database.handle.store.session().await.unwrap();
    let repaired = backend_pid(&fresh).await;
    assert_ne!(poisoned, repaired);
    drop(fresh);
    assert!(
        !reconnect
            .force_recreate("read-only during cooldown", None)
            .await
    );
    let unchanged = database.handle.store.session().await.unwrap();
    assert_eq!(backend_pid(&unchanged).await, repaired);
    drop(unchanged);
    let fresh_policy = recovery(&database, ReconnectHistory::default());
    assert!(fresh_policy.force_recreate("probe", None).await);

    let forced = database.handle.store.session().await.unwrap();
    let replaced = backend_pid(&forced).await;
    assert_ne!(repaired, replaced);
    drop(forced);
    database.close().await;

    assert!(!reconnect.reconnect("closed", None).await);

    assert!(!reconnect.force_recreate("closed", None).await);
}

#[test]
fn proxy_state_sink_publishes_spend_row_count() {
    let state = ProxyState::default();
    state.set_spend_logs_row_count(42);

    assert_eq!(
        state.get_proxy_state_variable(ProxyStateVariable::SpendLogsRowCount),
        42
    );
}

fn recovery(
    database: &ConfigDatabase,
    history: ReconnectHistory<PostgresStore>,
) -> PostgresReconnect {
    let engine = PostgresLifecycle {
        availability: Arc::clone(&database.handle.availability),
        generation: None,
        cancel: CancellationToken::new(),
        reader: None,
        reader_generation: None,
        probe_timeout: Duration::from_secs(5),
        store: Arc::clone(&database.handle.store),
    };
    let settings = ReconnectSettings {
        cooldown: Duration::from_secs(60),
        escalation_threshold: 1,
        watchdog_timeout: Duration::from_secs(5),
        auth_timeout: Duration::from_secs(2),
        auth_lock_timeout: Duration::from_millis(100),
    };
    PostgresReconnect {
        url: Some(SecretString::from("postgres://localhost/writer")),
        policy: AuthReconnect::new(engine, settings, SystemClock, TokioLock::default(), history),
    }
}

#[tokio::test]
async fn repeated_watchdog_failures_respect_cooldown_and_escalate() {
    let database = ConfigDatabase::open(Vec::new()).await;
    let reconnect = recovery(&database, ReconnectHistory::default());
    let after_cooldown = recovery(
        &database,
        ReconnectHistory {
            last_attempt: Some(Instant::now().checked_sub(Duration::from_secs(61)).unwrap()),
            consecutive_failures: 1,
            engine_dead: false,
            failed_repairs: Vec::new(),
        },
    );
    database.close().await;
    assert!(!reconnect.reconnect("first", None).await);
    assert_eq!(reconnect.policy.snapshot().consecutive_failures, 1);
    assert!(!reconnect.reconnect("second", None).await);
    assert_eq!(reconnect.policy.snapshot().consecutive_failures, 1);
    assert!(!reconnect.policy.snapshot().engine_dead);
    assert!(!reconnect.force_recreate("forced", None).await);
    assert_eq!(reconnect.policy.snapshot().consecutive_failures, 1);
    assert!(!reconnect.policy.snapshot().engine_dead);
    assert!(!after_cooldown.force_recreate("read-only", None).await);
    assert_eq!(after_cooldown.policy.snapshot().consecutive_failures, 2);
    assert!(after_cooldown.policy.snapshot().engine_dead);
}

async fn backend_pid(client: &Client) -> i32 {
    client
        .query_one("SELECT pg_backend_pid()", &[])
        .await
        .unwrap()
        .get(0)
}
