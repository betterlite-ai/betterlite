#![cfg(test)]

use std::collections::BTreeMap;
use std::convert::Infallible;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, RwLock};

use super::{start, unavailable};
use crate::lifespan::tests::TRACING_CONFIG;
use betterlite_config::loader::ConfigLoader;
use betterlite_logging::clickhouse::clickhouse_logging::storage::ClickHouseStorage;
use betterlite_logging::registry::CallbackRegistry;
use betterlite_logging::registry::phases::CallbackList;
use betterlite_logging::trace_types::SpendLogRecord;
use betterlite_server::app::callbacks::telemetry::fixtures::CountingReceiver;
use betterlite_server::app::callbacks::telemetry::receiver::Receiver;
use betterlite_server_ops::trace_lifecycle::spend_logger::CALLBACK_NAME;
use betterlite_server_ops::tracing_routes::receiver::TraceRuntime;
use rstest::rstest;

#[derive(Default)]
struct Storage(AtomicUsize);

impl ClickHouseStorage for Storage {
    type Error = Infallible;
    async fn insert_rows(&self, _: &str, _: &[SpendLogRecord]) -> Result<(), Infallible> {
        Ok(())
    }
    async fn ensure_schema(&self, traces: u32, spend: u32) -> Result<(), Infallible> {
        assert_eq!((traces, spend), (30, 90));
        self.0.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
}

#[tokio::test]
async fn spend_logger_shares_registry() {
    let config = ConfigLoader {
        lookup: BTreeMap::from([("CLICKHOUSE_URL".to_owned(), "http://localhost".to_owned())]),
    }
    .load(TRACING_CONFIG)
    .unwrap();
    let registry = Arc::new(RwLock::new(CallbackRegistry::new(30)));
    let storage = Arc::new(Storage::default());
    let runtime: Arc<dyn TraceRuntime> = Arc::new(CountingReceiver::default());
    let started = start(&config, &registry, |_| {
        Ok(Receiver {
            storage: Arc::clone(&storage),
            runtime: Arc::clone(&runtime),
        })
    })
    .await
    .unwrap()
    .unwrap();
    assert!(Arc::ptr_eq(&runtime, &started.receiver));
    assert_eq!(storage.0.load(Ordering::SeqCst), 1);
    {
        let held = registry.read().unwrap();
        let [entry] = held.list_identities(CallbackList::Success) else {
            panic!("expected a single spend logger")
        };
        assert_eq!(entry.class_name, CALLBACK_NAME);
    }
    started.session.close().await.unwrap();
    let closed = registry.read().unwrap();
    assert!(closed.list_identities(CallbackList::Success).is_empty());
    assert!(closed.list_identities(CallbackList::Failure).is_empty());
    assert!(closed.list_identities(CallbackList::Callbacks).is_empty());
}

#[rstest]
#[case::missing_url(BTreeMap::new())]
#[case::missing_backend(BTreeMap::from([("CLICKHOUSE_URL".to_owned(), "http://localhost".to_owned())]))]
#[tokio::test]
async fn unavailable_without_native_store(#[case] lookup: BTreeMap<String, String>) {
    let config = ConfigLoader { lookup }.load(TRACING_CONFIG).unwrap();
    let callbacks = Arc::new(RwLock::new(CallbackRegistry::new(30)));
    assert!(
        start(&config, &callbacks, unavailable)
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        callbacks
            .read()
            .unwrap()
            .list_identities(CallbackList::Success)
            .is_empty()
    );
}
