use std::collections::BTreeMap;
use std::future::{Future, pending, ready};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use betterlite_db::finops::vantage_settings::{VantageSettingsWrite, set_vantage_settings};
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_logging::finops::focus::engine::ExportSettings;
use betterlite_logging::focus_records::destinations::FocusTimeWindow;
use betterlite_logging::focus_records::transformer::UsageRow;
use betterlite_logging::mavvrik_delivery::api::MetricsMarker;
use betterlite_server_spend::finops::cloudzero::schedule::{
    CloudZeroLogger, CloudZeroSettings, EXPORT_JOB_NAME, ExportPipeline,
};
use betterlite_server_spend::finops::focus::export::{
    FocusEngineFactory, FocusExporter, FocusLogger, FocusLoggerDeps, FocusLoggerParams,
};
use betterlite_server_spend::finops::focus::export_schedule::{
    FOCUS_USAGE_DATA_JOB_NAME, FocusLoggerType, RegisteredFocusLogger, ScheduleTrigger,
};
use betterlite_server_spend::finops::mavvrik::export::{
    MavvrikEngineFactory, MavvrikExporter, MavvrikFocusLogger, MavvrikLoggerDeps,
};
use betterlite_server_spend::finops::mavvrik::schedule::{
    MavvrikLoggerType, RegisteredMavvrikLogger,
};
use betterlite_server_spend::finops::vantage::VANTAGE_USAGE_DATA_JOB_NAME;
use betterlite_server_spend::finops::vantage::export::{VantageExportLogger, VantageLogger};
use betterlite_server_spend::finops::vantage::settings::VantageLoggerParams;
use betterlite_server_spend::finops::vantage::store::{VantageCallbackList, VantageLoggers};
use chrono::{DateTime, TimeZone as _, Utc};
use futures_util::FutureExt as _;
use jiff::tz::TimeZoneDatabase;
use secrecy::{ExposeSecret as _, SecretString};
use tokio_util::task::TaskTracker;

use super::super::finops::{CallbackNames, ExportCallbacks, FinopsExports};
use super::super::trigger::{interval_trigger, schedule_trigger};
use super::support::{
    Case, FakeError, FakeTransport, FixedClock, RecordingLease, cipher, fixed_now,
    handle_without_database,
};
use crate::background_jobs::ports::{SpendExportKind, SpendExports as _, VantageSetup};
use crate::deployment_sync::ports::DatabaseHandle;
use crate::job_scheduler::BoxFuture;
type ObservedDestination = (Option<String>, Option<String>, Option<String>);

#[derive(Clone)]
struct FakeFocusFactory {
    count: Arc<AtomicUsize>,
    destination: Arc<Mutex<Option<ObservedDestination>>>,
}

impl FakeFocusFactory {
    fn counting(count: Arc<AtomicUsize>) -> Self {
        Self {
            count,
            destination: Arc::new(Mutex::new(None)),
        }
    }

    fn observed_destination(&self) -> Option<ObservedDestination> {
        self.destination
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

struct FakeFocusEngine(Arc<AtomicUsize>);

impl FocusExporter for FakeFocusEngine {
    type Error = FakeError;

    fn export_all(
        &self,
        _limit: Option<i64>,
    ) -> impl Future<Output = Result<(), FakeError>> + Send {
        self.0.fetch_add(1, Ordering::SeqCst);
        ready(Ok(()))
    }

    fn export_window(
        &self,
        _window: &FocusTimeWindow,
        _limit: Option<i64>,
    ) -> impl Future<Output = Result<(), FakeError>> + Send {
        self.0.fetch_add(1, Ordering::SeqCst);
        ready(Ok(()))
    }
}

impl FocusEngineFactory for FakeFocusFactory {
    type Engine = FakeFocusEngine;

    fn create(&self, settings: ExportSettings) -> Result<FakeFocusEngine, FakeError> {
        let observed = (
            settings
                .destination_config
                .api_key
                .as_ref()
                .map(|value| value.expose_secret().to_owned()),
            settings
                .destination_config
                .integration_token
                .as_ref()
                .map(|value| value.expose_secret().to_owned()),
            settings.destination_config.base_url,
        );
        *self
            .destination
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(observed);
        Ok(FakeFocusEngine(Arc::clone(&self.count)))
    }
}

#[derive(Clone)]
struct FakeMavvrikFactory(Arc<AtomicUsize>);

struct FakeMavvrikEngine(Arc<AtomicUsize>);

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
        self.0.fetch_add(1, Ordering::SeqCst);
        ready(Err(FakeError))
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
        Ok(FakeMavvrikEngine(Arc::clone(&self.0)))
    }
}

const fn empty_env() -> BTreeMap<String, String> {
    BTreeMap::new()
}

fn focus_logger(
    factory: FakeFocusFactory,
    frequency: &str,
    interval_seconds: Option<i64>,
) -> Arc<FocusLogger<FakeFocusFactory>> {
    let logger = FocusLogger::new(
        &empty_env(),
        FocusLoggerParams {
            provider: None,
            export_format: None,
            frequency: Some(frequency.to_owned()),
            cron_offset_minute: None,
            interval_seconds,
            prefix: None,
            destination_config: None,
        },
        FocusLoggerDeps {
            factory,
            clock: Arc::new(FixedClock::at_fixed_now()),
            pod_lock: None,
            tasks: TaskTracker::new(),
        },
    )
    .ok()
    .unwrap();
    Arc::new(logger)
}

fn vantage_logger(factory: FakeFocusFactory, loggers: &VantageLoggers) {
    let logger_value = VantageLogger::new(
        &empty_env(),
        VantageLoggerParams {
            api_key: None,
            integration_token: None,
            base_url: None,
            frequency: Some(String::from("hourly")),
            interval_seconds: None,
            cron_offset_minute: None,
        },
        FocusLoggerDeps {
            factory,
            clock: Arc::new(FixedClock::at_fixed_now()),
            pod_lock: None,
            tasks: TaskTracker::new(),
        },
    )
    .ok()
    .unwrap();
    let export_logger: Arc<dyn VantageExportLogger> = Arc::new(logger_value);
    loggers.register(export_logger, VantageCallbackList::Callbacks);
}

fn cloudzero_logger(
    lease: Arc<RecordingLease>,
    interval_minutes: i64,
) -> Arc<CloudZeroLogger<FakeTransport, FixedClock>> {
    Arc::new(CloudZeroLogger {
        settings: CloudZeroSettings {
            api_key: None,
            connection_id: None,
            timezone: String::from("UTC"),
            interval_minutes,
            max_fetched_records: 100,
        },
        pipeline: ExportPipeline {
            store: PostgresStore { pool: None },
            timezone_database: TimeZoneDatabase::none(),
            clock: FixedClock::at_fixed_now(),
            transport: FakeTransport,
        },
        lease: Some(lease),
    })
}

type TestExports = FinopsExports<FakeFocusFactory, FakeMavvrikFactory, FakeTransport, FixedClock>;

fn callback_names(names: &[&str]) -> CallbackNames {
    let current: Vec<String> = names.iter().map(|name| (*name).to_owned()).collect();
    let read = move || -> BoxFuture<'static, ExportCallbacks> {
        let snapshot = current.clone();
        Box::pin(async move { ExportCallbacks::from(snapshot) })
    };
    Arc::new(read)
}

fn base_exports(database: DatabaseHandle) -> TestExports {
    FinopsExports {
        database,
        cipher: Arc::new(cipher()),
        vantage_loggers: Arc::new(VantageLoggers::new()),
        general_has_room: Arc::new(|| true),
        names: callback_names(&[]),
        cloudzero_loggers: Mutex::new(Vec::new()),
        focus_loggers: Mutex::new(Vec::new()),
        mavvrik_loggers: Vec::new(),
        focus_factory: FakeFocusFactory::counting(Arc::new(AtomicUsize::new(0))),
        mavvrik_factory: FakeMavvrikFactory(Arc::new(AtomicUsize::new(0))),
        environment: empty_env(),
        clock: Arc::new(FixedClock::at_fixed_now()),
        pod_lock: None,
        tasks: TaskTracker::new(),
        cloudzero_transport: FakeTransport,
        cloudzero_clock: FixedClock::at_fixed_now(),
        timezone_database: TimeZoneDatabase::none(),
        lease: None,
    }
}

async fn seed_vantage(handle: &DatabaseHandle) {
    let client = handle.client();
    set_vantage_settings(
        Some(client),
        &cipher(),
        &VantageSettingsWrite {
            api_key: SecretString::from(String::from("vantage-key")),
            integration_token: SecretString::from(String::from("vantage-token")),
            base_url: String::from("https://vantage.example"),
        },
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn export_setup_vantage_in_config_needs_no_database() {
    let mut exports = base_exports(handle_without_database());
    exports.names = callback_names(&["vantage"]);
    assert_eq!(exports.setup().await.vantage, VantageSetup::Absent);
    vantage_logger(exports.focus_factory.clone(), &exports.vantage_loggers);
    let setup = exports.setup().await;
    assert_eq!(setup.vantage, VantageSetup::InConfig);
    assert!(!setup.cloudzero);
}

#[tokio::test]
async fn export_setup_vantage_states_from_database() {
    let case = Case::new().await;
    let handle = case.handle();
    let missing = base_exports(handle).setup().await;
    assert_eq!(missing.vantage, VantageSetup::Absent);
    assert!(!missing.cloudzero);
    let seed_handle = case.handle();
    seed_vantage(&seed_handle).await;
    let in_database = base_exports(case.handle()).setup().await;
    assert_eq!(in_database.vantage, VantageSetup::InDatabase);
    let mut both = base_exports(case.handle());
    both.names = callback_names(&["vantage"]);
    vantage_logger(both.focus_factory.clone(), &both.vantage_loggers);
    let in_both = both.setup().await;
    assert_eq!(in_both.vantage, VantageSetup::InConfigAndDatabase);
    case.close().await;
}

#[tokio::test]
async fn export_setup_reports_cloudzero_from_config_callbacks() {
    let mut exports = base_exports(handle_without_database());
    exports.names = callback_names(&["cloudzero"]);
    let setup = exports.setup().await;
    assert!(setup.cloudzero);
    exports.names = callback_names(&[]);
    let absent = exports.setup().await;
    assert!(!absent.cloudzero);
}

#[tokio::test]
async fn export_cloudzero_job_runs_when_configured_and_is_absent_otherwise() {
    let absent = base_exports(handle_without_database());
    assert!(absent.job(SpendExportKind::CloudZero).await.is_none());
    let lease = Arc::new(RecordingLease::granting());
    let mut configured = base_exports(handle_without_database());
    configured.names = callback_names(&["cloudzero"]);
    configured.cloudzero_loggers = Mutex::new(vec![cloudzero_logger(Arc::clone(&lease), 15)]);
    let job = configured.job(SpendExportKind::CloudZero).await.unwrap();
    assert_eq!(job.id, EXPORT_JOB_NAME);
    assert!(!job.replace_existing);
    assert!(job.trigger.next_fire_time(None, fixed_now()).is_some());
    (job.run)().await;
    assert_eq!(lease.acquired.load(Ordering::SeqCst), 1);
    assert_eq!(lease.released.load(Ordering::SeqCst), 1);
    assert_eq!(
        lease.ids.lock().unwrap().clone(),
        vec![
            format!("acquire:{EXPORT_JOB_NAME}"),
            format!("release:{EXPORT_JOB_NAME}"),
        ]
    );
}

#[tokio::test]
async fn export_focus_job_needs_logger_and_runs_engine_once() {
    let absent = base_exports(handle_without_database());
    assert!(absent.job(SpendExportKind::Focus).await.is_none());
    let counter = Arc::new(AtomicUsize::new(0));
    let factory = FakeFocusFactory::counting(Arc::clone(&counter));
    let mut exports = base_exports(handle_without_database());
    exports.focus_factory = FakeFocusFactory::counting(Arc::clone(&counter));
    exports.focus_loggers = Mutex::new(vec![RegisteredFocusLogger {
        logger: focus_logger(factory, "interval", Some(120)),
        logger_type: FocusLoggerType::Focus,
    }]);
    let job = exports.job(SpendExportKind::Focus).await.unwrap();
    assert_eq!(job.id, FOCUS_USAGE_DATA_JOB_NAME);
    assert!(!job.replace_existing);
    assert!(job.trigger.next_fire_time(None, fixed_now()).is_some());
    (job.run)().await;
    assert_eq!(counter.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn export_focus_job_is_absent_for_unsupported_frequency() {
    let factory = FakeFocusFactory::counting(Arc::new(AtomicUsize::new(0)));
    let mut exports = base_exports(handle_without_database());
    exports.focus_loggers = Mutex::new(vec![RegisteredFocusLogger {
        logger: focus_logger(factory, "weekly", None),
        logger_type: FocusLoggerType::Focus,
    }]);
    assert!(exports.job(SpendExportKind::Focus).await.is_none());
}

#[tokio::test]
async fn export_vantage_job_runs_registered_logger_once() {
    let counter = Arc::new(AtomicUsize::new(0));
    let factory = FakeFocusFactory::counting(Arc::clone(&counter));
    let loggers = Arc::new(VantageLoggers::new());
    vantage_logger(factory, &loggers);
    let mut exports = base_exports(handle_without_database());
    exports.vantage_loggers = loggers;
    exports.names = callback_names(&["vantage"]);
    let job = exports.job(SpendExportKind::Vantage).await.unwrap();
    assert_eq!(job.id, VANTAGE_USAGE_DATA_JOB_NAME);
    assert!(!job.replace_existing);
    assert!(job.trigger.next_fire_time(None, fixed_now()).is_some());
    (job.run)().await;
    assert_eq!(counter.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn export_vantage_job_is_absent_without_setup() {
    let exports = base_exports(handle_without_database());
    assert!(exports.job(SpendExportKind::Vantage).await.is_none());
}

#[tokio::test]
async fn export_mavvrik_job_runs_lazy_logger_once() {
    let absent = base_exports(handle_without_database());
    assert!(absent.job(SpendExportKind::Mavvrik).await.is_none());
    let counter = Arc::new(AtomicUsize::new(0));
    let mut exports = base_exports(handle_without_database());
    exports.names = callback_names(&["mavvrik"]);
    exports.mavvrik_factory = FakeMavvrikFactory(Arc::clone(&counter));
    let job = exports.job(SpendExportKind::Mavvrik).await.unwrap();
    assert_eq!(job.id, "mavvrik_focus_export_usage_data");
    assert!(job.replace_existing);
    assert!(job.trigger.next_fire_time(None, fixed_now()).is_some());
    (job.run)().await;
    assert_eq!(counter.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn export_mavvrik_job_uses_registered_logger() {
    let counter = Arc::new(AtomicUsize::new(0));
    let factory = FakeMavvrikFactory(Arc::clone(&counter));
    let logger = MavvrikFocusLogger::new(
        &empty_env(),
        factory,
        MavvrikLoggerDeps {
            clock: Arc::new(FixedClock::at_fixed_now()),
            pod_lock: None,
            tasks: TaskTracker::new(),
        },
    )
    .ok()
    .unwrap();
    let mut exports = base_exports(handle_without_database());
    exports.mavvrik_loggers = vec![RegisteredMavvrikLogger {
        logger: Arc::new(logger),
        logger_type: MavvrikLoggerType::Mavvrik,
    }];
    let job = exports.job(SpendExportKind::Mavvrik).await.unwrap();
    assert_eq!(job.id, "mavvrik_focus_export_usage_data");
    (job.run)().await;
    assert_eq!(counter.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn export_register_vantage_from_db_adds_logger() {
    let case = Case::new().await;
    let empty = base_exports(case.handle());
    empty.register_vantage_from_db().await;
    assert!(empty.vantage_loggers.snapshot().is_empty());
    let seed_handle = case.handle();
    seed_vantage(&seed_handle).await;
    let mut full = base_exports(case.handle());
    full.general_has_room = Arc::new(|| false);
    full.register_vantage_from_db().await;
    assert!(full.vantage_loggers.snapshot().is_empty());
    drop(full);
    let handle = case.handle();
    let mut exports = base_exports(handle);
    exports.focus_factory = FakeFocusFactory::counting(Arc::new(AtomicUsize::new(0)));
    exports.register_vantage_from_db().await;
    let registered = exports.vantage_loggers.snapshot();
    assert_eq!(registered.len(), 1);
    assert!(
        exports
            .vantage_loggers
            .has_registered_in(VantageCallbackList::Callbacks)
    );
    registered[0]
        .export_usage_data(None, None, None)
        .await
        .unwrap();
    assert_eq!(
        exports.focus_factory.observed_destination(),
        Some((
            Some(String::from("vantage-key")),
            Some(String::from("vantage-token")),
            Some(String::from("https://vantage.example")),
        ))
    );
    case.close().await;
}

#[tokio::test]
async fn export_register_vantage_from_db_without_database_does_nothing() {
    let exports = base_exports(handle_without_database());
    exports.register_vantage_from_db().await;
    assert!(exports.vantage_loggers.snapshot().is_empty());
}

#[test]
fn export_triggers_reject_invalid_shapes_and_accept_valid() {
    assert!(interval_trigger(-1_i64).is_none());
    assert!(interval_trigger(60_i64).is_some());
    let origin = fixed_now();
    assert!(
        schedule_trigger(ScheduleTrigger::Cron {
            hour: None,
            minute: 0,
            second: 1,
        })
        .is_none()
    );
    assert!(
        schedule_trigger(ScheduleTrigger::Cron {
            hour: None,
            minute: 0,
            second: 0,
        })
        .unwrap()
        .next_fire_time(None, origin)
        .is_some()
    );
    assert_eq!(
        schedule_trigger(ScheduleTrigger::Cron {
            hour: Some(9),
            minute: 30,
            second: 0,
        })
        .unwrap()
        .next_fire_time(None, origin),
        Some(Utc.with_ymd_and_hms(2026, 1, 16, 9, 30, 0).unwrap())
    );
    let interval = schedule_trigger(ScheduleTrigger::Interval { seconds: 120 }).unwrap();
    assert!(interval.next_fire_time(None, origin).is_some());
    assert!(schedule_trigger(ScheduleTrigger::Interval { seconds: -5 }).is_none());
}

// vantage_logger.py:117-129 needs only the already registered instance to bind the job.
#[tokio::test]
async fn bind_after_settings_read_fails() {
    let case = Case::new().await;
    let mut exports = base_exports(case.handle());
    seed_vantage(&exports.database).await;
    let count = Arc::new(AtomicUsize::new(0));
    exports.focus_factory = FakeFocusFactory::counting(Arc::clone(&count));
    assert_eq!(exports.setup().await.vantage, VantageSetup::InDatabase);
    exports.register_vantage_from_db().await;
    exports.database.store.pool.as_ref().unwrap().close();
    exports.names = Arc::new(|| Box::pin(pending()));
    let job = exports
        .job(SpendExportKind::Vantage)
        .now_or_never()
        .unwrap()
        .unwrap();
    let removed = exports
        .vantage_loggers
        .remove_from_list(VantageCallbackList::Callbacks);
    assert_eq!(removed, 1);
    (job.run)().await;
    assert_eq!(count.load(Ordering::SeqCst), 1);
    case.close().await;
}
