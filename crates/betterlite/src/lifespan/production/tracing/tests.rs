#![cfg(test)]

use std::sync::{Arc, RwLock};
use std::time::Duration;

use betterlite_logging::clickhouse::clickhouse_logging::context::LensAnalysis;
use betterlite_logging::clickhouse::clickhouse_logging::settings::ClickHouseSettings;
use betterlite_logging::registry::CallbackRegistry;
use betterlite_logging::registry::phases::CallbackList;
use betterlite_server_ops::trace_lifecycle::native::NativeReceivers;
use betterlite_server_ops::trace_lifecycle::spend_logger::{CALLBACK_NAME, ClickHouseSpendLoggers};
use betterlite_server_ops::trace_lifecycle::testing::EmptyReceivers;
use secrecy::SecretString;
use tokio_util::task::TaskTracker;

use super::started;

fn registry() -> Arc<RwLock<CallbackRegistry>> {
    Arc::new(RwLock::new(CallbackRegistry::new(30)))
}

fn spend_loggers() -> ClickHouseSpendLoggers {
    ClickHouseSpendLoggers {
        settings: ClickHouseSettings {
            database: "litellm".to_owned(),
            url: SecretString::from("http://clickhouse:8123".to_owned()),
            batch_size: 10,
            flush_interval: Duration::from_secs(3600),
            max_buffered_rows: 1000,
            max_retries: 0,
        },
        tasks: TaskTracker::new(),
        lens: LensAnalysis::default(),
    }
}

fn spend_loggers_in(callbacks: &RwLock<CallbackRegistry>, list: CallbackList) -> usize {
    let held = callbacks.read().unwrap();
    held.list_identities(list)
        .iter()
        .filter(|identity| identity.class_name == CALLBACK_NAME)
        .count()
}

#[tokio::test]
async fn a_working_receiver_registers_the_spend_logger_until_close() {
    let callbacks = registry();
    let start = started(true, &EmptyReceivers, &spend_loggers(), &callbacks)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(spend_loggers_in(&callbacks, CallbackList::Callbacks), 1);
    assert_eq!(spend_loggers_in(&callbacks, CallbackList::Success), 1);
    assert_eq!(spend_loggers_in(&callbacks, CallbackList::Failure), 1);
    start.session.close().await.unwrap();
    assert_eq!(spend_loggers_in(&callbacks, CallbackList::Callbacks), 0);
    assert_eq!(spend_loggers_in(&callbacks, CallbackList::Success), 0);
    start.session.close().await.unwrap();
    assert_eq!(spend_loggers_in(&callbacks, CallbackList::Failure), 0);
}

#[tokio::test]
async fn tracing_off_starts_nothing() {
    let callbacks = registry();
    let start = started(false, &EmptyReceivers, &spend_loggers(), &callbacks).await;
    assert!(start.unwrap().is_none());
    assert_eq!(spend_loggers_in(&callbacks, CallbackList::Success), 0);
}

// no native trace store exists, so the production step warns and the trace routes keep answering 501
#[tokio::test]
async fn without_a_native_store_the_step_answers_none() {
    let callbacks = registry();
    let start = started(true, &NativeReceivers, &NativeReceivers, &callbacks).await;
    assert!(start.unwrap().is_none());
    assert_eq!(spend_loggers_in(&callbacks, CallbackList::Success), 0);
}
