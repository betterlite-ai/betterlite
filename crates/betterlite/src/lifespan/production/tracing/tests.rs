#![cfg(test)]

use std::collections::BTreeMap;
use std::convert::Infallible;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, RwLock};

use super::{NoStore, start, unavailable};
use crate::lifespan::tests::TRACING_CONFIG;
use betterlite_config::loader::ConfigLoader;
use betterlite_logging::clickhouse::clickhouse_logging::storage::ClickHouseStorage;
use betterlite_logging::registry::CallbackRegistry;
use betterlite_logging::registry::phases::CallbackList;
use betterlite_logging::trace_types::SpendLogRecord;
use betterlite_server::app::callbacks::telemetry::fixtures::CountingReceiver;
use betterlite_server::app::callbacks::telemetry::receiver::{Receiver, spend_loggers};
use betterlite_server_ops::trace_lifecycle::error::{ReceiverFailure as _, StartupFailure};
use betterlite_server_ops::trace_lifecycle::spend_logger::CALLBACK_NAME;
use betterlite_server_ops::tracing_routes::receiver::TraceRuntime;
use rstest::rstest;
use secrecy::ExposeSecret as _;
use std::time::Duration;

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
async fn unavailable_without_store(#[case] lookup: BTreeMap<String, String>) {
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

#[test]
fn unavailable_reasons() {
    let absent = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load(TRACING_CONFIG)
    .unwrap();
    let configured = ConfigLoader {
        lookup: BTreeMap::from([("CLICKHOUSE_URL".to_owned(), "http://localhost".to_owned())]),
    }
    .load(TRACING_CONFIG)
    .unwrap();
    let Err(missing) = unavailable(&absent.sections.agent_tracing) else {
        panic!("missing URL unexpectedly started")
    };
    let Err(backend) = unavailable(&configured.sections.agent_tracing) else {
        panic!("missing bridge unexpectedly started")
    };
    assert_eq!(missing.startup_failure(), StartupFailure::MissingSetting);
    assert_eq!(backend.startup_failure(), StartupFailure::Runtime);
}

#[test]
fn automatic_batch_settings() {
    let environment = BTreeMap::from([
        ("CLICKHOUSE_URL".to_owned(), "http://localhost".to_owned()),
        ("CLICKHOUSE_DATABASE".to_owned(), "tenant".to_owned()),
    ]);
    let config = ConfigLoader {
        lookup: environment,
    }
    .load(TRACING_CONFIG)
    .unwrap();
    let privacy = Arc::new(config.sections.logging_privacy);
    let automatic = spend_loggers(&config.sections.agent_tracing, privacy);
    assert_eq!(automatic.settings.url.expose_secret(), "http://localhost");
    assert_eq!(automatic.settings.database, "tenant");
    assert_eq!(automatic.settings.batch_size, 10_000);
    assert_eq!(automatic.settings.max_retries, 3);
    assert_eq!(automatic.settings.max_buffered_rows, 200_000);
    assert_eq!(automatic.settings.flush_interval, Duration::from_secs(1));
}

#[tokio::test]
async fn unavailable_rejects_writes() {
    NoStore.ensure_schema(30, 90).await.unwrap_err();
    NoStore.insert_rows("spend", &[]).await.unwrap_err();
}
