#![cfg(test)]

use std::future::ready;
use std::ptr;
use std::sync::{Arc, Mutex, PoisonError, RwLock};

use betterlite_config::sections::prometheus_budget_refresh::Settings as PrometheusBudgetSettings;
use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::queues::pod_lock::cache::RedisLockCache;
use betterlite_db::queues::pod_lock::owner::PodId;
use betterlite_db::queues::pod_lock::{NoPodLockEventSink, PodLockManager};
use betterlite_logging::callback_logger::CallbackLogger;
use betterlite_logging::callback_logger::prometheus_jobs::{BudgetRefreshTarget, PrometheusJobs};
use betterlite_logging::registry::identity::CallbackIdentity;
use betterlite_logging::registry::phases::CallbackList;
use betterlite_logging::registry::sink::CallbackSink;
use betterlite_logging::registry::{CallbackRegistry, Registration};
use betterlite_models::capture_rate::settings::SpendCaptureProvider;
use betterlite_server::spend::capture_rate::CaptureRatePublisher as _;
use futures_util::future::BoxFuture;
use indexmap::IndexMap;
use rust_decimal::Decimal;
use uuid::Uuid;

use super::{PrometheusLoggers, prometheus_budget};
use crate::config_boot::test_support::capture_logs;

const DEFAULT_BUDGET: &str = "default-end-user-budget";

#[derive(Clone, Debug, PartialEq, Eq)]
struct Refresh {
    store: usize,
    lock: Option<usize>,
    default_budget_id: Option<String>,
}

// a Prometheus logger that records what each job hands it
#[derive(Default)]
struct RecordingJobs {
    rates: Mutex<Vec<(String, Option<Decimal>)>>,
    refreshes: Mutex<Vec<Refresh>>,
}

impl RecordingJobs {
    fn rates(&self) -> Vec<(String, Option<Decimal>)> {
        self.rates
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn refreshes(&self) -> Vec<Refresh> {
        self.refreshes
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

impl CallbackLogger for RecordingJobs {
    fn callback_name(&self) -> &'static str {
        "PrometheusLogger"
    }

    fn prometheus_jobs(&self) -> Option<&dyn PrometheusJobs> {
        Some(self)
    }
}

impl PrometheusJobs for RecordingJobs {
    fn set_spend_capture_rate(&self, api_provider: &str, capture_rate: Option<Decimal>) {
        self.rates
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push((api_provider.to_owned(), capture_rate));
    }

    fn refresh_budget_metrics<'job>(
        &'job self,
        target: BudgetRefreshTarget<'job>,
    ) -> BoxFuture<'job, ()> {
        self.refreshes
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(Refresh {
                store: address(target.stores.writer.as_ref()),
                lock: target.lock.map(address),
                default_budget_id: target.default_budget_id.map(str::to_owned),
            });
        Box::pin(ready(()))
    }
}

// a logger that is not Prometheus, so no job reaches it
struct PlainLogger;

impl CallbackLogger for PlainLogger {
    fn callback_name(&self) -> &'static str {
        "plain"
    }
}

fn address<Value>(value: &Value) -> usize {
    ptr::from_ref(value).addr()
}

fn registry() -> Arc<RwLock<CallbackRegistry>> {
    Arc::new(RwLock::new(CallbackRegistry::new(30)))
}

fn register(
    callbacks: &RwLock<CallbackRegistry>,
    name: &str,
    logger: Arc<dyn CallbackLogger>,
    list: CallbackList,
) {
    let identity = CallbackIdentity {
        class_name: name.to_owned(),
        attributes: IndexMap::new(),
    };
    let registered = callbacks
        .write()
        .unwrap_or_else(PoisonError::into_inner)
        .register(identity, CallbackSink::Logger(logger), list);
    assert_eq!(registered, Registration::Registered);
}

struct BudgetParts {
    callbacks: Arc<RwLock<CallbackRegistry>>,
    stores: RoutedStores,
    lock: Arc<PodLockManager<RedisLockCache>>,
}

fn budget_parts() -> BudgetParts {
    BudgetParts {
        callbacks: registry(),
        stores: RoutedStores::writer_only(Arc::new(PostgresStore { pool: None })),
        lock: Arc::new(PodLockManager::new(
            None,
            60_i64,
            Arc::new(NoPodLockEventSink),
            PodId::try_from(Uuid::new_v4()).unwrap(),
        )),
    }
}

fn settings(initialize_budget_metrics: bool) -> PrometheusBudgetSettings {
    PrometheusBudgetSettings {
        initialize_budget_metrics,
        refresh_interval_minutes: 15,
    }
}

#[test]
fn prometheus_loggers_publish_reaches_each_prometheus_logger_once() {
    let first = Arc::new(RecordingJobs::default());
    let second = Arc::new(RecordingJobs::default());
    let callbacks = registry();
    register(
        &callbacks,
        "prometheus",
        Arc::<RecordingJobs>::clone(&first),
        CallbackList::Callbacks,
    );
    register(
        &callbacks,
        "plain",
        Arc::new(PlainLogger),
        CallbackList::Callbacks,
    );
    register(
        &callbacks,
        "PrometheusLogger",
        Arc::<RecordingJobs>::clone(&first),
        CallbackList::Success,
    );
    register(
        &callbacks,
        "second",
        Arc::<RecordingJobs>::clone(&second),
        CallbackList::Failure,
    );
    let loggers = PrometheusLoggers { callbacks };

    loggers.publish(SpendCaptureProvider::Openai, Some(Decimal::new(5, 1)));
    loggers.publish(SpendCaptureProvider::Openai, None);

    let expected = vec![
        ("openai".to_owned(), Some(Decimal::new(5, 1))),
        ("openai".to_owned(), None),
    ];
    assert_eq!(first.rates(), expected);
    assert_eq!(second.rates(), expected);
}

#[test]
fn prometheus_loggers_the_flag_off_schedules_no_budget_job() {
    let parts = budget_parts();
    let loggers = Arc::new(PrometheusLoggers {
        callbacks: parts.callbacks,
    });

    let budget = prometheus_budget(settings(false), loggers, parts.stores, parts.lock, None);

    assert!(budget.refresh.is_none());
    assert_eq!(budget.settings, settings(false));
}

#[tokio::test]
async fn prometheus_loggers_a_run_without_a_prometheus_logger_does_nothing() {
    let (logs, _guard) = capture_logs();
    let parts = budget_parts();
    register(
        &parts.callbacks,
        "plain",
        Arc::new(PlainLogger),
        CallbackList::Callbacks,
    );
    let loggers = Arc::new(PrometheusLoggers {
        callbacks: Arc::clone(&parts.callbacks),
    });
    let budget = prometheus_budget(settings(true), loggers, parts.stores, parts.lock, None);

    let run = budget.refresh.unwrap();
    run().await;

    assert!(logs.contents().contains("found 0 prometheus loggers"));
}

#[tokio::test]
async fn prometheus_loggers_a_run_refreshes_the_first_prometheus_logger() {
    let parts = budget_parts();
    let first = Arc::new(RecordingJobs::default());
    let second = Arc::new(RecordingJobs::default());
    let loggers = Arc::new(PrometheusLoggers {
        callbacks: Arc::clone(&parts.callbacks),
    });
    let expected = Refresh {
        store: address(parts.stores.writer.as_ref()),
        lock: Some(address(parts.lock.as_ref())),
        default_budget_id: Some(DEFAULT_BUDGET.to_owned()),
    };
    let budget = prometheus_budget(
        settings(true),
        loggers,
        parts.stores,
        parts.lock,
        Some(DEFAULT_BUDGET.to_owned()),
    );
    register(
        &parts.callbacks,
        "prometheus",
        Arc::<RecordingJobs>::clone(&first),
        CallbackList::Callbacks,
    );
    register(
        &parts.callbacks,
        "second",
        Arc::<RecordingJobs>::clone(&second),
        CallbackList::Success,
    );

    let run = budget.refresh.unwrap();
    run().await;

    assert_eq!(first.refreshes(), vec![expected]);
    assert!(second.refreshes().is_empty());
}
