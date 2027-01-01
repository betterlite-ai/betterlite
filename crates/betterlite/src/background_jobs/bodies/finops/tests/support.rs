use std::collections::BTreeMap;
use std::future::{Future, ready};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError, Weak};
use std::thread;

use async_trait::async_trait;
use betterlite_config::sections::callback_settings::names::CallbackName;
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::migration_ledger::baseline::{PACKAGED_CATALOGS, catalog_statements};
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::stored_cipher::DbCipher;
use betterlite_logging::callback_logger::CallbackLogger;
use betterlite_logging::callback_logger::resolver::LoggerResolver;
use betterlite_logging::finops::cloudzero::delivery::transport::{
    BillingDropRequest, BillingTransport, Clock as CloudClock,
};
use betterlite_logging::finops::focus::engine::ExportSettings;
use betterlite_logging::finops::metering::clock::UtcClock;
use betterlite_logging::focus_records::destinations::FocusTimeWindow;
use betterlite_logging::focus_records::transformer::UsageRow;
use betterlite_logging::mavvrik_delivery::api::MetricsMarker;
use betterlite_logging::registry::error::RegistryError;
use betterlite_logging::registry::identity::CallbackIdentity;
use betterlite_postgres_fixture::connection::PostgresFixture;
use betterlite_secrets::secret_codec::diagnostics::TracingDiagnostics;
use betterlite_secrets::secret_codec::{Algorithm, CipherSettings, OsNonces};
use betterlite_server::app::callbacks::hooks::rate_limit::v3;
use betterlite_server_spend::finops::cloudzero::schedule::lease::UsageExportLease;
use betterlite_server_spend::finops::focus::error::ScheduleError;
use betterlite_server_spend::finops::focus::export::{FocusEngineFactory, FocusExporter};
use betterlite_server_spend::finops::focus::export_schedule::ScheduleTrigger;
use betterlite_server_spend::finops::mavvrik::export::{MavvrikEngineFactory, MavvrikExporter};
use betterlite_server_spend::finops::vantage::error::VantageExportError;
use betterlite_server_spend::finops::vantage::export::VantageExportLogger;
use betterlite_server_spend::finops::vantage::store::VantageLoggers;
use chrono::{DateTime, TimeZone as _, Utc};
use clap::Parser;
use deadpool_postgres::{Manager, Pool};
use futures_util::future::{BoxFuture as FutureBox, FutureExt as _};
use jiff::tz::TimeZoneDatabase;
use secrecy::{ExposeSecret as _, SecretString};
use thiserror::Error;
use tokio::task::yield_now;
use tokio_postgres::NoTls;
use tokio_util::task::TaskTracker;

use super::super::{CallbackNames, ExportCallbacks, FinopsExports};
use crate::deployment_sync::ports::DatabaseHandle;
use crate::job_scheduler::BoxFuture;

const CIPHER_KEY: &str = "b10385-test-key";

#[derive(Parser)]
struct Environment {
    #[arg(long, env = "POSTGRES_TEST_URL")]
    url: Option<String>,
}

fn test_url() -> Option<SecretString> {
    Environment::parse_from(["b10385"])
        .url
        .map(SecretString::from)
}

pub(super) struct Case {
    fixture: PostgresFixture,
    pub(super) store: Arc<PostgresStore>,
}

impl Case {
    pub(super) async fn new() -> Self {
        let fixture = PostgresFixture::provision_with_statements(
            test_url().as_ref(),
            catalog_statements(&PACKAGED_CATALOGS).unwrap(),
        )
        .resolve()
        .await
        .unwrap();
        let config = fixture.options.url.expose_secret().parse().unwrap();
        let manager = Manager::new(config, NoTls);
        let pool = Pool::builder(manager).max_size(2).build().unwrap();
        Self {
            fixture,
            store: Arc::new(PostgresStore { pool: Some(pool) }),
        }
    }

    pub(super) async fn close(self) {
        if let Some(pool) = &self.store.pool {
            pool.close();
        }
        yield_now().await;
        self.fixture.close_async().await.unwrap();
    }
}

pub(super) fn handle_without_database() -> DatabaseHandle {
    DatabaseHandle {
        store: Arc::new(PostgresStore { pool: None }),
        reader: Arc::new(PostgresStore { pool: None }),
        availability: Arc::new(Availability::default()),
        reconnect: None,
    }
}

pub(super) fn cipher() -> DbCipher {
    DbCipher {
        settings: CipherSettings {
            signing_key: Some(SecretString::from(CIPHER_KEY.to_owned())),
            algorithm: Algorithm::XSalsa20Poly1305,
        },
        nonces: OsNonces,
        diagnostics: TracingDiagnostics,
    }
}

pub(super) fn fixed_now() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 1, 15, 12, 0, 0).unwrap()
}

#[derive(Clone, Copy)]
pub(super) struct FixedClock(pub(super) DateTime<Utc>);

impl FixedClock {
    pub(super) fn at_fixed_now() -> Self {
        Self(fixed_now())
    }
}

impl UtcClock for FixedClock {
    fn now(&self) -> DateTime<Utc> {
        self.0
    }
}

impl CloudClock for FixedClock {
    fn now(&self) -> DateTime<Utc> {
        self.0
    }
}

pub(super) fn environment_from(entries: &[(&str, &str)]) -> BTreeMap<String, String> {
    entries
        .iter()
        .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
        .collect()
}

#[derive(Debug, Clone, Copy, Error)]
#[error("the fake failed")]
pub(super) struct FakeError;

pub(super) struct FactoryCounts {
    pub(super) creates: AtomicUsize,
    pub(super) exports: AtomicUsize,
}

impl FactoryCounts {
    pub(super) fn empty() -> Arc<Self> {
        Arc::new(Self {
            creates: AtomicUsize::new(0),
            exports: AtomicUsize::new(0),
        })
    }
}

#[derive(Clone)]
pub(super) struct FakeFocusFactory {
    pub(super) counts: Arc<FactoryCounts>,
}

impl FakeFocusFactory {
    pub(super) fn counting(counts: Arc<FactoryCounts>) -> Self {
        Self { counts }
    }
}

pub(super) struct FakeFocusEngine(Arc<FactoryCounts>);

impl FocusExporter for FakeFocusEngine {
    type Error = FakeError;

    fn export_all(
        &self,
        _limit: Option<i64>,
    ) -> impl Future<Output = Result<(), FakeError>> + Send {
        self.0.exports.fetch_add(1, Ordering::SeqCst);
        ready(Ok(()))
    }

    fn export_window(
        &self,
        _window: &FocusTimeWindow,
        _limit: Option<i64>,
    ) -> impl Future<Output = Result<(), FakeError>> + Send {
        self.0.exports.fetch_add(1, Ordering::SeqCst);
        ready(Ok(()))
    }
}

impl FocusEngineFactory for FakeFocusFactory {
    type Engine = FakeFocusEngine;

    fn create(&self, _settings: ExportSettings) -> Result<FakeFocusEngine, FakeError> {
        self.counts.creates.fetch_add(1, Ordering::SeqCst);
        Ok(FakeFocusEngine(Arc::clone(&self.counts)))
    }
}

#[derive(Clone)]
pub(super) struct FakeMavvrikFactory {
    counts: Arc<FactoryCounts>,
}

impl FakeMavvrikFactory {
    pub(super) fn counting(counts: Arc<FactoryCounts>) -> Self {
        Self { counts }
    }
}

pub(super) struct FakeMavvrikEngine(Arc<FactoryCounts>);

impl MavvrikExporter for FakeMavvrikEngine {
    type Error = FakeError;

    fn metrics_marker(&self) -> impl Future<Output = Result<MetricsMarker, FakeError>> + Send {
        ready(Ok(MetricsMarker::Epoch(fixed_now().timestamp())))
    }

    fn usage_rows(
        &self,
        _limit: i64,
        _start_time: DateTime<Utc>,
        _end_time: DateTime<Utc>,
    ) -> impl Future<Output = Result<Vec<UsageRow>, FakeError>> + Send {
        self.0.exports.fetch_add(1, Ordering::SeqCst);
        ready(Ok(Vec::new()))
    }

    fn payload(&self, _rows: &[UsageRow]) -> Result<Vec<u8>, FakeError> {
        Ok(Vec::new())
    }

    fn filename(&self, _window: &FocusTimeWindow) -> Result<String, FakeError> {
        Ok(String::from("mavvrik.csv"))
    }

    fn deliver(
        &self,
        _content: &[u8],
        _window: &FocusTimeWindow,
        _filename: &str,
    ) -> impl Future<Output = Result<(), FakeError>> + Send {
        ready(Ok(()))
    }
}

impl MavvrikEngineFactory for FakeMavvrikFactory {
    type Engine = FakeMavvrikEngine;

    fn create(&self, _settings: ExportSettings) -> Result<FakeMavvrikEngine, FakeError> {
        self.counts.creates.fetch_add(1, Ordering::SeqCst);
        Ok(FakeMavvrikEngine(Arc::clone(&self.counts)))
    }
}

#[derive(Clone)]
pub(super) struct FakeTransport;

impl BillingTransport for FakeTransport {
    type Error = FakeError;

    fn post<'request>(
        &'request self,
        _request: &'request BillingDropRequest<'request>,
    ) -> impl Future<Output = Result<(), FakeError>> + Send + 'request {
        ready(Ok(()))
    }
}

pub(super) struct RecordingLease {
    pub(super) available: AtomicBool,
    pub(super) outcome: Option<bool>,
    pub(super) acquired: AtomicUsize,
    pub(super) released: AtomicUsize,
    pub(super) ids: Mutex<Vec<String>>,
}

impl RecordingLease {
    pub(super) fn granting() -> Self {
        Self {
            available: AtomicBool::new(true),
            outcome: Some(true),
            acquired: AtomicUsize::new(0),
            released: AtomicUsize::new(0),
            ids: Mutex::new(Vec::new()),
        }
    }
}

#[async_trait]
impl UsageExportLease for RecordingLease {
    fn redis_available(&self) -> bool {
        self.available.load(Ordering::SeqCst)
    }

    async fn acquire_lock(&self, cronjob_id: &str) -> Option<bool> {
        self.acquired.fetch_add(1, Ordering::SeqCst);
        self.ids
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(format!("acquire:{cronjob_id}"));
        self.outcome
    }

    async fn release_lock(&self, cronjob_id: &str) {
        self.released.fetch_add(1, Ordering::SeqCst);
        self.ids
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(format!("release:{cronjob_id}"));
    }
}

#[derive(Clone)]
pub(super) struct NameList {
    names: Arc<Mutex<Vec<String>>>,
}

impl NameList {
    pub(super) fn holding(names: &[&str]) -> Self {
        let list: Vec<String> = names.iter().map(|name| (*name).to_owned()).collect();
        Self {
            names: Arc::new(Mutex::new(list)),
        }
    }

    pub(super) fn set(&self, names: &[&str]) {
        let next: Vec<String> = names.iter().map(|name| (*name).to_owned()).collect();
        *self.names.lock().unwrap_or_else(PoisonError::into_inner) = next;
    }

    pub(super) fn reader(&self) -> CallbackNames {
        let names = Arc::clone(&self.names);
        let read = move || -> BoxFuture<'static, ExportCallbacks> {
            let current = names.lock().unwrap_or_else(PoisonError::into_inner).clone();
            Box::pin(async move { ExportCallbacks::from(current) })
        };
        Arc::new(read)
    }
}

pub(super) type TestExports =
    FinopsExports<FakeFocusFactory, FakeMavvrikFactory, FakeTransport, FixedClock>;

pub(super) fn base_exports(database: DatabaseHandle, names: CallbackNames) -> TestExports {
    FinopsExports {
        database,
        cipher: Arc::new(cipher()),
        vantage_loggers: Arc::new(VantageLoggers::new()),
        names,
        cloudzero_loggers: Mutex::new(Vec::new()),
        focus_loggers: Mutex::new(Vec::new()),
        mavvrik_loggers: Vec::new(),
        focus_factory: FakeFocusFactory::counting(FactoryCounts::empty()),
        mavvrik_factory: FakeMavvrikFactory::counting(FactoryCounts::empty()),
        environment: environment_from(&[]),
        clock: Arc::new(FixedClock::at_fixed_now()),
        pod_lock: None,
        tasks: TaskTracker::new(),
        cloudzero_transport: FakeTransport,
        cloudzero_clock: FixedClock::at_fixed_now(),
        timezone_database: TimeZoneDatabase::none(),
        lease: None,
    }
}

pub(super) struct TestLogger(pub(super) &'static str);

impl CallbackLogger for TestLogger {
    fn callback_name(&self) -> &str {
        self.0
    }
}

pub(super) struct TestResolver;

impl LoggerResolver for TestResolver {
    fn resolve(
        &self,
        name: &str,
        _params: &BTreeMap<String, String>,
    ) -> Result<Option<Arc<dyn CallbackLogger>>, RegistryError> {
        let callback = CallbackName::from_name(name).unwrap();
        let reported = if callback == CallbackName::DynamicRateLimiterV3 {
            v3::CLASS_NAME
        } else {
            callback.as_str()
        };
        Ok(Some(Arc::new(TestLogger(reported))))
    }
}

pub(super) struct TransferLogger {
    pub(super) inner: Arc<dyn VantageExportLogger>,
    pub(super) loggers: Weak<VantageLoggers>,
    pub(super) pending: AtomicBool,
}

impl VantageExportLogger for TransferLogger {
    fn registration_identity(&self) -> CallbackIdentity {
        // The store reads the key just before inserting the replacement into its first list.
        if self.pending.swap(false, Ordering::SeqCst) {
            thread::scope(|scope| {
                let export = scope.spawn(|| {
                    let selected = self.loggers.upgrade().unwrap().snapshot();
                    assert_eq!(selected.len(), 1);
                    selected[0]
                        .export_usage_data(None, None, None)
                        .now_or_never()
                        .unwrap()
                        .unwrap();
                });
                export.join().unwrap();
            });
        }
        self.inner.registration_identity()
    }

    fn scheduler_trigger(&self) -> Result<ScheduleTrigger, ScheduleError> {
        self.inner.scheduler_trigger()
    }

    fn initialize_focus_export_job(&self) -> FutureBox<'_, Result<(), VantageExportError>> {
        self.inner.initialize_focus_export_job()
    }

    fn export_usage_data(
        &self,
        limit: Option<i64>,
        start_time_utc: Option<DateTime<Utc>>,
        end_time_utc: Option<DateTime<Utc>>,
    ) -> FutureBox<'_, Result<(), VantageExportError>> {
        self.inner
            .export_usage_data(limit, start_time_utc, end_time_utc)
    }
}
