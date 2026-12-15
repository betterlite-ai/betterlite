#![cfg(test)]

use crate::startup_checks::database_steps::lifecycle::postgres::PostgresLifecycle;
use betterlite_db::auth_reconnect::lock::TokioLock;
use betterlite_db::auth_reconnect::probe::writer_is_read_only;
use deadpool_postgres::Client;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use betterlite_db::db_lifecycle::ProxyStateSink as _;
use betterlite_db::db_lifecycle::read_only::ReconnectControl as _;

use super::PostgresReconnect;
use crate::proxy_state::{ProxyState, ProxyStateVariable};
use crate::startup_checks::database_steps::tests::ConfigDatabase;
use crate::startup_checks::database_steps::tests::support::capture_logs;

#[tokio::test]
async fn reconnect_and_force_recreate_succeed_with_a_writable_database() {
    let database = ConfigDatabase::open(Vec::new()).await;
    let reconnect = recovery(&database);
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
    assert!(reconnect.force_recreate("probe", None).await);

    let forced = database.handle.store.session().await.unwrap();
    let replaced = backend_pid(&forced).await;
    assert_ne!(repaired, replaced);
    drop(forced);
    database.close().await;
    let (logs, _guard) = capture_logs();
    assert!(!reconnect.reconnect("closed", None).await);
    assert!(
        logs.contents()
            .contains("could not recover a writable session. reason=closed")
    );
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

fn recovery(database: &ConfigDatabase) -> PostgresReconnect {
    PostgresReconnect {
        gate: TokioLock::default(),
        database: PostgresLifecycle {
            availability: Arc::clone(&database.handle.availability),
            generation: None,
            reader: None,
            reader_generation: None,
            probe_timeout: Duration::from_secs(5),
            store: Arc::clone(&database.handle.store),
        },
    }
}

async fn backend_pid(client: &Client) -> i32 {
    client
        .query_one("SELECT pg_backend_pid()", &[])
        .await
        .unwrap()
        .get(0)
}
