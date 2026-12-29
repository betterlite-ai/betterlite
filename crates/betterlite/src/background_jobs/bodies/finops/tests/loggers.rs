use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock};

use betterlite_config::sections::settings::JsonValue;
use betterlite_logging::callback_logger::CallbackLogger;
use betterlite_logging::callback_logger::resolver::LoggerResolver;
use betterlite_logging::registry::CallbackRegistry;
use betterlite_logging::registry::error::RegistryError;
use betterlite_server_spend::finops::cloudzero::schedule::CloudZeroLogger;
use betterlite_server_spend::finops::cloudzero::schedule::EXPORT_JOB_NAME;
use betterlite_server_spend::finops::cloudzero::schedule::lease::UsageExportLease;
use betterlite_server_spend::finops::focus::export::{
    FocusLogger, FocusLoggerDeps, FocusLoggerParams,
};
use betterlite_server_spend::finops::focus::export_schedule::{
    FOCUS_USAGE_DATA_JOB_NAME, FocusLoggerType, RegisteredFocusLogger,
};
use betterlite_server_spend::finops::vantage::VANTAGE_USAGE_DATA_JOB_NAME;
use betterlite_server_spend::finops::vantage::export::{VantageExportLogger, VantageLogger};
use betterlite_server_spend::finops::vantage::settings::VantageLoggerParams;
use betterlite_server_spend::finops::vantage::store::{VantageCallbackList, VantageLoggers};
use secrecy::ExposeSecret as _;
use tokio_util::task::TaskTracker;

use super::super::setup::{VantageEvents, bind};
use super::super::{CallbackName, Memberships, logger_entry};
use super::callbacks;
use super::support::{
    FakeFocusFactory, FakeTransport, FixedClock, NameList, RecordingLease, TestExports,
    base_exports, environment_from, fixed_now, handle_without_database,
};
use crate::background_jobs::ports::{SpendExportKind, SpendExports as _, VantageSetup};
use crate::deployment_sync::callback_lists::RegistryCallbackLists;
use crate::deployment_sync::callbacks::{
    CallbackEntry, CallbackList, CallbackLists, CallbackState,
};

fn focus_deps(factory: FakeFocusFactory) -> FocusLoggerDeps<FakeFocusFactory> {
    FocusLoggerDeps {
        factory,
        clock: Arc::new(FixedClock::at_fixed_now()),
        pod_lock: None,
        tasks: TaskTracker::new(),
    }
}

fn focus_logger(factory: FakeFocusFactory) -> Arc<FocusLogger<FakeFocusFactory>> {
    let environment = environment_from(&[]);
    let deps = focus_deps(factory);
    match FocusLogger::new(&environment, FocusLoggerParams::default(), deps) {
        Ok(logger) => Arc::new(logger),
        Err(error) => panic!("focus logger failed: {error:?}"),
    }
}

fn vantage_logger(factory: FakeFocusFactory) -> Arc<dyn VantageExportLogger> {
    VantageLogger::new(
        &environment_from(&[]),
        VantageLoggerParams::default(),
        focus_deps(factory),
    )
    .map(Arc::new)
    .ok()
    .unwrap()
}

async fn bind_yaml(exports: &TestExports) -> CallbackState {
    let mut settings = callbacks(100);
    settings.callbacks = (exports.names)().await.names;
    let factory = exports.focus_factory.clone();
    let events = VantageEvents {
        yaml: Memberships::from_yaml(&settings, Some(&[])),
        loggers: Arc::clone(&exports.vantage_loggers),
        build: Box::new(move |environment| {
            let deps = focus_deps(factory.clone());
            let logger =
                VantageLogger::new(environment, VantageLoggerParams::default(), deps).ok()?;
            Some(Arc::new(logger))
        }),
    };
    let registry = Arc::new(RwLock::new(CallbackRegistry::new(100)));
    let (state, _) = bind(
        Arc::new(RegistryCallbackLists::new(registry)),
        events,
        &exports.environment,
    );
    state
}

struct TestLogger(CallbackName);

impl CallbackLogger for TestLogger {
    fn callback_name(&self) -> &str {
        self.0.as_str()
    }
}

struct TestResolver;

impl LoggerResolver for TestResolver {
    fn resolve(
        &self,
        name: &str,
        _params: &BTreeMap<String, String>,
    ) -> Result<Option<Arc<dyn CallbackLogger>>, RegistryError> {
        let callback = CallbackName::from_name(name).unwrap();
        Ok(Some(Arc::new(TestLogger(callback))))
    }
}

#[test]
fn shared_logger_removal_keeps_vantage() {
    let registry = CallbackRegistry::new(100).with_resolver(Arc::new(TestResolver));
    let original: Arc<dyn CallbackLists> =
        Arc::new(RegistryCallbackLists::new(Arc::new(RwLock::new(registry))));
    let exports = base_exports(handle_without_database(), NameList::holding(&[]).reader());
    let loggers = Arc::clone(&exports.vantage_loggers);
    let events = VantageEvents {
        yaml: Memberships::from_yaml(&callbacks(100), None),
        loggers: Arc::clone(&loggers),
        build: Box::new(move |_| Some(vantage_logger(exports.focus_factory.clone()))),
    };
    let (mut state, _) = bind(Arc::clone(&original), events, &BTreeMap::new());
    let both = serde_json::from_str(r#"{"success_callback":["focus","vantage"]}"#).unwrap();
    state.sync(Some(&both)).unwrap();
    let focus = (CallbackList::SuccessCallback, logger_entry("focus"));
    assert!(original.entries().contains(&focus));
    let first = loggers.snapshot();
    assert_eq!(first.len(), 1);
    let only = serde_json::from_str(r#"{"success_callback":["vantage"]}"#).unwrap();
    state.sync(Some(&only)).unwrap();
    assert!(!original.entries().contains(&focus));
    assert!(loggers.has_registered_in(VantageCallbackList::Success));
    assert!(loggers.has_registered_in(VantageCallbackList::AsyncSuccess));
    assert!(Arc::ptr_eq(&first[0], &loggers.snapshot()[0]));
    state.sync(None).unwrap();
    assert!(original.entries().is_empty());
    assert!(loggers.snapshot().is_empty());
}

#[test]
fn failed_yaml_logger_can_retry_on_sync() {
    let mut settings = callbacks(15);
    settings.success_callback.push("vantage".to_owned());
    let exports = base_exports(handle_without_database(), NameList::holding(&[]).reader());
    let loggers = Arc::clone(&exports.vantage_loggers);
    let events = VantageEvents {
        yaml: Memberships::from_yaml(&settings, Some(&[])),
        loggers: Arc::clone(&loggers),
        build: Box::new(move |env| {
            let deps = focus_deps(exports.focus_factory.clone());
            let logger = VantageLogger::new(env, VantageLoggerParams::default(), deps).ok()?;
            Some(Arc::new(logger))
        }),
    };
    let registry = Arc::new(RwLock::new(CallbackRegistry::new(15)));
    let invalid = environment_from(&[("FOCUS_CRON_OFFSET", "soon")]);
    let (mut state, _) = bind(
        Arc::new(RegistryCallbackLists::new(registry)),
        events,
        &invalid,
    );
    assert!(loggers.snapshot().is_empty());
    let config = serde_json::from_str(r#"{"success_callback":["vantage"]}"#).unwrap();
    state.environment = environment_from(&[("FOCUS_CRON_OFFSET", "5")]);
    state.sync(Some(&config)).unwrap();
    // The failed constructor left the YAML name in the synchronous list.
    assert!(!loggers.has_registered_in(VantageCallbackList::Success));
    assert!(loggers.has_registered_in(VantageCallbackList::AsyncSuccess));
    state.sync(None).unwrap();
    assert!(loggers.snapshot().is_empty());
}

#[test]
fn rejected_event_caches_logger() {
    let registry = Arc::new(RwLock::new(CallbackRegistry::new(1)));
    let exports = base_exports(handle_without_database(), NameList::holding(&[]).reader());
    let calls = Arc::new(AtomicUsize::new(0));
    let builds = Arc::clone(&calls);
    let loggers = Arc::new(VantageLoggers::new());
    let events = VantageEvents {
        yaml: Memberships::from_yaml(&callbacks(1), Some(&[])),
        loggers: Arc::clone(&loggers),
        build: Box::new(move |environment| {
            assert_eq!(environment["VANTAGE_BASE_URL"], "first");
            builds.fetch_add(1, Ordering::SeqCst);
            Some(vantage_logger(exports.focus_factory.clone()))
        }),
    };
    let (mut state, _) = bind(
        Arc::new(RegistryCallbackLists::new(registry)),
        events,
        &BTreeMap::new(),
    );
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    let config = serde_json::from_str(r#"{"success_callback":["vantage"]}"#).unwrap();
    let snapshot = environment_from(&[("VANTAGE_BASE_URL", "first")]);
    state.environment = snapshot;
    state.sync(Some(&config)).unwrap();
    state.environment.clear();
    state.sync(Some(&config)).unwrap();
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert!(loggers.snapshot().is_empty());
}

#[test]
fn shared_registration_preserves_yaml_events() {
    let registry = CallbackRegistry::new(100).with_resolver(Arc::new(TestResolver));
    let original: Arc<dyn CallbackLists> =
        Arc::new(RegistryCallbackLists::new(Arc::new(RwLock::new(registry))));
    let exports = base_exports(handle_without_database(), NameList::holding(&[]).reader());
    let mut settings = callbacks(100);
    settings.success_callback.push("vantage".to_owned());
    let loggers = Arc::clone(&exports.vantage_loggers);
    let events = VantageEvents {
        yaml: Memberships::from_yaml(&settings, None),
        loggers: Arc::clone(&loggers),
        build: Box::new(move |_| Some(vantage_logger(exports.focus_factory.clone()))),
    };
    let (mut state, _) = bind(Arc::clone(&original), events, &BTreeMap::new());
    let yaml = loggers.snapshot();
    assert_eq!(yaml.len(), 1);
    let general = serde_json::from_str(r#"{"callbacks":["vantage"]}"#).unwrap();
    state.sync(Some(&general)).unwrap();
    assert!(!original.entries().is_empty());
    assert!(loggers.has_registered_in(VantageCallbackList::Failure));
    state.sync(None).unwrap();
    assert!(original.entries().is_empty());
    assert!(!loggers.has_registered_in(VantageCallbackList::Failure));
    assert!(!loggers.has_registered_in(VantageCallbackList::AsyncFailure));
    assert!(loggers.has_registered_in(VantageCallbackList::Success));
    assert!(loggers.has_registered_in(VantageCallbackList::AsyncSuccess));
    assert!(Arc::ptr_eq(&yaml[0], &loggers.snapshot()[0]));
}

#[test]
fn sync_restores_displaced_name() {
    let registry = CallbackRegistry::new(1).with_resolver(Arc::new(TestResolver));
    let original: Arc<dyn CallbackLists> =
        Arc::new(RegistryCallbackLists::new(Arc::new(RwLock::new(registry))));
    original.add_name(CallbackList::SuccessCallback, "vantage");
    let before = original.entries();
    let loggers = Arc::new(VantageLoggers::new());
    let exports = base_exports(handle_without_database(), NameList::holding(&[]).reader());
    let events = VantageEvents {
        yaml: Memberships {
            limit: 1,
            entries: Vec::new(),
            requested: Vec::new(),
        },
        loggers: Arc::clone(&loggers),
        build: Box::new(move |_| Some(vantage_logger(exports.focus_factory.clone()))),
    };
    let (mut state, available) = bind(Arc::clone(&original), events, &BTreeMap::new());
    let config: JsonValue = serde_json::from_str(
        r#"{"callbacks":["plain"],"success_callback":["vantage",null,"vantage"]}"#,
    )
    .unwrap();
    assert!(available());
    state.sync(Some(&config)).unwrap();
    assert!(!available());
    assert!(!original.entries().contains(&before[0]));
    assert!(original.entries().contains(&(
        CallbackList::Callbacks,
        CallbackEntry::Name("plain".to_owned())
    )));
    assert!(!loggers.has_registered_in(VantageCallbackList::Success));
    assert!(loggers.has_registered_in(VantageCallbackList::AsyncSuccess));
    state.sync(Some(&config)).unwrap();
    assert!(!loggers.has_registered_in(VantageCallbackList::Success));
    state.sync(None).unwrap();
    assert!(available());
    assert_eq!(original.entries(), before);
    assert!(loggers.snapshot().is_empty());
}

fn single_focus_logger(exports: &TestExports) -> Arc<FocusLogger<FakeFocusFactory>> {
    let entries = exports.focus_loggers.lock().unwrap();
    assert_eq!(entries.len(), 1);
    Arc::clone(&entries.first().unwrap().logger)
}

fn focus_logger_types(exports: &TestExports) -> Vec<FocusLoggerType> {
    exports
        .focus_loggers
        .lock()
        .unwrap()
        .iter()
        .map(|entry| entry.logger_type)
        .collect()
}

fn single_cloudzero_logger(
    exports: &TestExports,
) -> Arc<CloudZeroLogger<FakeTransport, FixedClock>> {
    let entries = exports.cloudzero_loggers.lock().unwrap();
    assert_eq!(entries.len(), 1);
    Arc::clone(entries.first().unwrap())
}

fn lease_events(lease: &RecordingLease) -> Vec<String> {
    lease.ids.lock().unwrap().clone()
}

fn assert_cloudzero_logger(
    logger: &CloudZeroLogger<FakeTransport, FixedClock>,
    usage_lease: &Arc<dyn UsageExportLease>,
) {
    assert_eq!(
        logger.settings.api_key.as_ref().unwrap().expose_secret(),
        "cloudzero-key"
    );
    assert_eq!(
        logger
            .settings
            .connection_id
            .as_ref()
            .unwrap()
            .expose_secret(),
        "conn-1"
    );
    assert_eq!(logger.settings.timezone, "America/New_York");
    assert_eq!(logger.settings.interval_minutes, 15);
    assert_eq!(logger.settings.max_fetched_records, 123);
    assert!(logger.pipeline.store.pool.is_none());
    assert_eq!(logger.pipeline.clock.0, fixed_now());
    assert!(Arc::ptr_eq(logger.lease.as_ref().unwrap(), usage_lease));
}

#[tokio::test]
async fn finops_names_are_read_per_call() {
    let names = NameList::holding(&["vantage"]);
    let exports = base_exports(handle_without_database(), names.reader());
    let _callbacks = bind_yaml(&exports).await;
    let initial = exports.setup().await;
    assert_eq!(initial.vantage, VantageSetup::InConfig);
    assert!(!initial.cloudzero);
    names.set(&["cloudzero"]);
    let changed = exports.setup().await;
    assert!(changed.cloudzero);
    assert_eq!(changed.vantage, VantageSetup::InConfig);
    let cloudzero = exports.job(SpendExportKind::CloudZero).await.unwrap();
    assert_eq!(cloudzero.id, EXPORT_JOB_NAME);
    assert!(exports.job(SpendExportKind::Focus).await.is_none());
    assert!(exports.job(SpendExportKind::Vantage).await.is_some());
    assert!(exports.job(SpendExportKind::Mavvrik).await.is_none());
    names.set(&["focus"]);
    assert!(exports.job(SpendExportKind::CloudZero).await.is_none());
    let focus = exports.job(SpendExportKind::Focus).await.unwrap();
    assert_eq!(focus.id, FOCUS_USAGE_DATA_JOB_NAME);
    names.set(&["mavvrik"]);
    assert!(exports.job(SpendExportKind::Vantage).await.is_some());
    assert!(exports.job(SpendExportKind::CloudZero).await.is_none());
    let mavvrik = exports.job(SpendExportKind::Mavvrik).await.unwrap();
    assert_eq!(mavvrik.id, "mavvrik_focus_export_usage_data");
    assert!(mavvrik.replace_existing);
    let final_setup = exports.setup().await;
    assert!(!final_setup.cloudzero);
    assert_eq!(final_setup.vantage, VantageSetup::InConfig);
}

#[tokio::test]
async fn finops_focus_name_schedules_one_focus_job() {
    let names = NameList::holding(&["focus"]);
    let exports = base_exports(handle_without_database(), names.reader());
    let counts = Arc::clone(&exports.focus_factory.counts);
    let job = exports.job(SpendExportKind::Focus).await.unwrap();
    assert_eq!(job.id, FOCUS_USAGE_DATA_JOB_NAME);
    assert!(!job.replace_existing);
    assert!(job.trigger.next_fire_time(None, fixed_now()).is_some());
    let first = single_focus_logger(&exports);
    assert_eq!(focus_logger_types(&exports), vec![FocusLoggerType::Focus]);
    assert_eq!(counts.creates.load(Ordering::SeqCst), 0);
    let second = exports.job(SpendExportKind::Focus).await.unwrap();
    assert_eq!(second.id, FOCUS_USAGE_DATA_JOB_NAME);
    let again = single_focus_logger(&exports);
    assert!(Arc::ptr_eq(&again, &first));
    assert_eq!(focus_logger_types(&exports), vec![FocusLoggerType::Focus]);
    (job.run)().await;
    assert_eq!(counts.creates.load(Ordering::SeqCst), 1);
    assert_eq!(counts.exports.load(Ordering::SeqCst), 1);
    (second.run)().await;
    assert_eq!(counts.creates.load(Ordering::SeqCst), 1);
    assert_eq!(counts.exports.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn finops_vantage_name_registers_one_logger() {
    let names = NameList::holding(&[]);
    let exports = base_exports(handle_without_database(), names.reader());
    let _empty = bind_yaml(&exports).await;
    assert!(exports.vantage_loggers.snapshot().is_empty());
    assert!(exports.job(SpendExportKind::Vantage).await.is_none());
    names.set(&["vantage"]);
    let _callbacks = bind_yaml(&exports).await;
    let counts = Arc::clone(&exports.focus_factory.counts);
    assert_eq!(exports.setup().await.vantage, VantageSetup::InConfig);
    let job = exports.job(SpendExportKind::Vantage).await.unwrap();
    assert_eq!(job.id, VANTAGE_USAGE_DATA_JOB_NAME);
    assert!(!job.replace_existing);
    assert!(job.trigger.next_fire_time(None, fixed_now()).is_some());
    let registered = exports.vantage_loggers.snapshot();
    assert_eq!(registered.len(), 1);
    assert!(
        exports
            .vantage_loggers
            .has_registered_in(VantageCallbackList::Callbacks)
    );
    let second = exports.job(SpendExportKind::Vantage).await.unwrap();
    assert_eq!(second.id, VANTAGE_USAGE_DATA_JOB_NAME);
    let again = exports.vantage_loggers.snapshot();
    assert_eq!(again.len(), 1);
    assert!(Arc::ptr_eq(&registered[0], &again[0]));
    assert_eq!(counts.creates.load(Ordering::SeqCst), 0);
    (job.run)().await;
    assert_eq!(counts.creates.load(Ordering::SeqCst), 1);
    assert_eq!(counts.exports.load(Ordering::SeqCst), 1);
    (second.run)().await;
    assert_eq!(counts.creates.load(Ordering::SeqCst), 1);
    assert_eq!(counts.exports.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn finops_cloudzero_name_builds_one_logger() {
    let names = NameList::holding(&["cloudzero"]);
    let mut exports = base_exports(handle_without_database(), names.reader());
    let lease = Arc::new(RecordingLease::granting());
    let lease_for_trait = Arc::clone(&lease);
    let usage_lease: Arc<dyn UsageExportLease> = lease_for_trait;
    exports.environment = environment_from(&[
        ("CLOUDZERO_API_KEY", "cloudzero-key"),
        ("CLOUDZERO_CONNECTION_ID", "conn-1"),
        ("CLOUDZERO_TIMEZONE", "America/New_York"),
        ("CLOUDZERO_EXPORT_INTERVAL_MINUTES", "15"),
        ("CLOUDZERO_MAX_FETCHED_DATA_RECORDS", "123"),
    ]);
    exports.lease = Some(Arc::clone(&usage_lease));
    let job = exports.job(SpendExportKind::CloudZero).await.unwrap();
    assert_eq!(job.id, EXPORT_JOB_NAME);
    assert!(!job.replace_existing);
    assert!(job.trigger.next_fire_time(None, fixed_now()).is_some());
    let logger = single_cloudzero_logger(&exports);
    assert_cloudzero_logger(&logger, &usage_lease);
    let second = exports.job(SpendExportKind::CloudZero).await.unwrap();
    assert_eq!(second.id, EXPORT_JOB_NAME);
    let again = single_cloudzero_logger(&exports);
    assert!(Arc::ptr_eq(&logger, &again));
    (job.run)().await;
    assert_eq!(lease.acquired.load(Ordering::SeqCst), 1);
    assert_eq!(lease.released.load(Ordering::SeqCst), 1);
    assert_eq!(
        lease_events(&lease),
        vec![
            format!("acquire:{EXPORT_JOB_NAME}"),
            format!("release:{EXPORT_JOB_NAME}"),
        ]
    );
}

#[tokio::test]
async fn finops_cloudzero_invalid_environment_skips_the_job() {
    let names = NameList::holding(&["cloudzero"]);
    let mut exports = base_exports(handle_without_database(), names.reader());
    exports.environment = environment_from(&[("CLOUDZERO_EXPORT_INTERVAL_MINUTES", "soon")]);
    assert!(exports.job(SpendExportKind::CloudZero).await.is_none());
    assert!(exports.cloudzero_loggers.lock().unwrap().is_empty());
}

#[tokio::test]
async fn finops_focus_constructor_failure_skips_the_job() {
    let names = NameList::holding(&["focus"]);
    let mut exports = base_exports(handle_without_database(), names.reader());
    exports.environment = environment_from(&[("FOCUS_CRON_OFFSET", "soon")]);
    assert!(exports.job(SpendExportKind::Focus).await.is_none());
    assert!(exports.focus_loggers.lock().unwrap().is_empty());
}

#[tokio::test]
async fn finops_vantage_constructor_failure_skips_the_job() {
    let names = NameList::holding(&["vantage"]);
    let mut exports = base_exports(handle_without_database(), names.reader());
    exports.environment = environment_from(&[("FOCUS_CRON_OFFSET", "soon")]);
    let _callbacks = bind_yaml(&exports).await;
    assert_eq!(exports.setup().await.vantage, VantageSetup::Absent);
    assert!(exports.job(SpendExportKind::Vantage).await.is_none());
    assert!(exports.vantage_loggers.snapshot().is_empty());
}

#[tokio::test]
async fn finops_focus_job_ignores_a_vantage_tagged_logger() {
    let names = NameList::holding(&[]);
    let mut exports = base_exports(handle_without_database(), names.reader());
    let counts = Arc::clone(&exports.focus_factory.counts);
    let logger = focus_logger(exports.focus_factory.clone());
    exports.focus_loggers = Mutex::new(vec![RegisteredFocusLogger {
        logger,
        logger_type: FocusLoggerType::Vantage,
    }]);
    assert!(exports.job(SpendExportKind::Focus).await.is_none());
    names.set(&["focus"]);
    let job = exports.job(SpendExportKind::Focus).await.unwrap();
    assert_eq!(job.id, FOCUS_USAGE_DATA_JOB_NAME);
    assert_eq!(
        focus_logger_types(&exports),
        vec![FocusLoggerType::Vantage, FocusLoggerType::Focus]
    );
    assert_eq!(counts.creates.load(Ordering::SeqCst), 0);
    (job.run)().await;
    assert_eq!(counts.creates.load(Ordering::SeqCst), 1);
    assert_eq!(counts.exports.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn finops_vantage_name_reuses_a_registered_logger() {
    let names = NameList::holding(&["vantage"]);
    let exports = base_exports(handle_without_database(), names.reader());
    let counts = Arc::clone(&exports.focus_factory.counts);
    let _callbacks = bind_yaml(&exports).await;
    let existing = exports.vantage_loggers.snapshot();
    assert_eq!(existing.len(), 1);
    exports.ensure_vantage_logger(
        VantageLoggerParams::default(),
        &[VantageCallbackList::Callbacks],
    );
    let job = exports.job(SpendExportKind::Vantage).await.unwrap();
    assert_eq!(job.id, VANTAGE_USAGE_DATA_JOB_NAME);
    let registered = exports.vantage_loggers.snapshot();
    assert_eq!(registered.len(), 1);
    assert!(Arc::ptr_eq(&registered[0], &existing[0]));
    assert_eq!(counts.creates.load(Ordering::SeqCst), 0);
    (job.run)().await;
    assert_eq!(counts.creates.load(Ordering::SeqCst), 1);
    assert_eq!(counts.exports.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn finops_exporters_need_their_callback_names() {
    let names = NameList::holding(&["other"]);
    let exports = base_exports(handle_without_database(), names.reader());
    let others = [String::from("other")];
    exports.ensure_focus_logger(&others);
    exports.ensure_cloudzero_logger(&others);
    assert_eq!(exports.setup().await.vantage, VantageSetup::Absent);
    assert!(exports.focus_loggers.lock().unwrap().is_empty());
    assert!(exports.cloudzero_loggers.lock().unwrap().is_empty());
    assert!(exports.vantage_loggers.snapshot().is_empty());
}
