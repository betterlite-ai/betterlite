#![cfg(test)]

use std::sync::Arc;
use std::time::Duration;

use betterlite_db::db_lifecycle::health::HealthFailure;
use betterlite_db::db_lifecycle::read_only::ReconnectControl as _;
use betterlite_db::db_lifecycle::{HealthFailureReporter as _, ProxyStateSink as _};

use super::{LoggingReporter, PostgresReconnect};
use crate::proxy_state::{ProxyState, ProxyStateVariable};
use crate::startup_checks::database_steps::tests::ConfigDatabase;
use crate::startup_checks::database_steps::tests::support::capture_logs;

#[tokio::test]
async fn reconnect_and_force_recreate_succeed_with_a_writable_database() {
    let database = ConfigDatabase::open(Vec::new()).await;
    let reconnect = PostgresReconnect {
        store: Arc::clone(&database.handle.store),
    };
    assert!(reconnect.reconnect("probe", None).await);
    assert!(reconnect.force_recreate("probe", None).await);

    database.close().await;
    assert!(!reconnect.reconnect("closed", None).await);
    assert!(!reconnect.force_recreate("closed", None).await);
}

#[tokio::test]
async fn logging_reporter_emits_health_failure() {
    let (logs, _guard) = capture_logs();
    LoggingReporter
        .report(HealthFailure {
            message: String::from("database probe failed"),
            duration: Duration::from_secs(1),
        })
        .await;

    assert!(
        logs.contents()
            .contains("LiteLLM Prisma Client Exception: database probe failed")
    );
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
