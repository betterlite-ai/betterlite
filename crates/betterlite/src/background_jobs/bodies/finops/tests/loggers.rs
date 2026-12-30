use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock, Weak};
use std::thread;

use betterlite_config::sections::callback_settings::Settings;
use betterlite_config::sections::callback_settings::names::CallbackName;
use betterlite_config::sections::settings::JsonValue;
use betterlite_logging::callback_logger::CallbackLogger;
use betterlite_logging::callback_logger::resolver::LoggerResolver;
use betterlite_logging::registry::CallbackRegistry;
use betterlite_logging::registry::error::RegistryError;
use betterlite_logging::registry::identity::CallbackIdentity;
use betterlite_logging::registry::phases::CallbackList as RegistryList;
use betterlite_logging::registry::sink::CallbackSink;
use betterlite_server_spend::finops::cloudzero::schedule::CloudZeroLogger;
use betterlite_server_spend::finops::cloudzero::schedule::EXPORT_JOB_NAME;
use betterlite_server_spend::finops::cloudzero::schedule::lease::UsageExportLease;
use betterlite_server_spend::finops::focus::error::ScheduleError;
use betterlite_server_spend::finops::focus::export::{
    FocusLogger, FocusLoggerDeps, FocusLoggerParams,
};
use betterlite_server_spend::finops::focus::export_schedule::{
    FOCUS_USAGE_DATA_JOB_NAME, FocusLoggerType, RegisteredFocusLogger, ScheduleTrigger,
};
use betterlite_server_spend::finops::vantage::VANTAGE_USAGE_DATA_JOB_NAME;
use betterlite_server_spend::finops::vantage::error::VantageExportError;
use betterlite_server_spend::finops::vantage::export::{VantageExportLogger, VantageLogger};
use betterlite_server_spend::finops::vantage::settings::VantageLoggerParams;
use betterlite_server_spend::finops::vantage::store::{VantageCallbackList, VantageLoggers};
use chrono::{DateTime, Utc};
use futures_util::future::{BoxFuture, FutureExt as _};
use indexmap::IndexMap;
use secrecy::ExposeSecret as _;
use tokio_util::task::TaskTracker;

use super::super::setup::admission::{Pending, pointfive_key};
use super::super::setup::{VantageEvents, bind};
use super::support::{
    FakeFocusFactory, FakeTransport, FixedClock, NameList, RecordingLease, TestExports,
    base_exports, environment_from, fixed_now, handle_without_database,
};
use crate::background_jobs::ports::{SpendExportKind, SpendExports as _, VantageSetup};
use crate::deployment_sync::callback_lists::RegistryCallbackLists;
use crate::deployment_sync::callbacks::{
    CallbackEntry, CallbackEvent, CallbackList, CallbackLists, CallbackState,
};
use crate::deployment_sync::error::DeploymentSyncError;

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

fn events(exports: &TestExports, registry: CallbackRegistry) -> VantageEvents {
    let factory = exports.focus_factory.clone();
    VantageEvents {
        registry: Arc::new(RwLock::new(registry)),
        loggers: Arc::clone(&exports.vantage_loggers),
        build: Box::new(move |environment| {
            let deps = focus_deps(factory.clone());
            let logger =
                VantageLogger::new(environment, VantageLoggerParams::default(), deps).ok()?;
            Some(Arc::new(logger))
        }),
    }
}

async fn bind_yaml(exports: &TestExports) {
    let mut settings = Settings::default();
    settings.max_callbacks = 100;
    settings.callbacks.extend((exports.names)().await.names);
    let source = events(exports, CallbackRegistry::new(100));
    let _registration = bind(source, &settings, &exports.environment);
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

fn shared_state(
    exports: &TestExports,
    settings: &Settings,
) -> (CallbackState, Arc<dyn CallbackLists>) {
    let registry = CallbackRegistry::new(100).with_resolver(Arc::new(TestResolver));
    let source = events(exports, registry);
    let original: Arc<dyn CallbackLists> =
        Arc::new(RegistryCallbackLists::new(Arc::clone(&source.registry)));
    let mut state = CallbackState::new(Arc::clone(&original));
    let mut limited = settings.clone();
    limited.max_callbacks = 100;
    state.vantage = Some(bind(source, &limited, &exports.environment));
    (state, original)
}

struct TransferLogger {
    inner: Arc<dyn VantageExportLogger>,
    loggers: Weak<VantageLoggers>,
    pending: AtomicBool,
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

    fn initialize_focus_export_job(&self) -> BoxFuture<'_, Result<(), VantageExportError>> {
        self.inner.initialize_focus_export_job()
    }

    fn export_usage_data(
        &self,
        limit: Option<i64>,
        start_time_utc: Option<DateTime<Utc>>,
        end_time_utc: Option<DateTime<Utc>>,
    ) -> BoxFuture<'_, Result<(), VantageExportError>> {
        self.inner
            .export_usage_data(limit, start_time_utc, end_time_utc)
    }
}

#[test]
fn exports_during_event_transfers() {
    let exports = base_exports(handle_without_database(), NameList::holding(&[]).reader());
    let mut source = events(&exports, CallbackRegistry::new(100));
    let env = &exports.environment;
    let loggers = &exports.vantage_loggers;
    let probe = Arc::new(TransferLogger {
        inner: (source.build)(env).unwrap(),
        loggers: Arc::downgrade(loggers),
        pending: AtomicBool::new(false),
    });
    let logger: Arc<dyn VantageExportLogger> = Arc::<TransferLogger>::clone(&probe);
    source.build = Box::new(move |_| Some(Arc::clone(&logger)));
    let mut settings = Settings::default();
    settings.max_callbacks = 1;
    let mut registration = bind(source, &settings, env);
    let success = BTreeSet::from([CallbackEvent::Success]);
    let failure = BTreeSet::from([CallbackEvent::Failure]);
    // A full asynchronous list still leaves the synchronous slot.
    assert!(!registration.admit(CallbackEvent::Success, [0, 1], env));
    assert!(loggers.has_registered_in(VantageCallbackList::Success));
    assert!(!loggers.has_registered_in(VantageCallbackList::AsyncSuccess));
    let initial = loggers.snapshot();
    probe.pending.store(true, Ordering::SeqCst);
    assert!(!registration.admit(CallbackEvent::Failure, [1, 0], env));
    registration.retain(&failure);
    assert!(!loggers.has_registered_in(VantageCallbackList::Success));
    assert!(!loggers.has_registered_in(VantageCallbackList::Failure));
    assert!(loggers.has_registered_in(VantageCallbackList::AsyncFailure));
    probe.pending.store(true, Ordering::SeqCst);
    assert!(!registration.admit(CallbackEvent::Success, [0, 0], env));
    registration.retain(&success);
    assert!(loggers.has_registered_in(VantageCallbackList::Success));
    assert!(!loggers.has_registered_in(VantageCallbackList::Failure));
    assert!(Arc::ptr_eq(&initial[0], &loggers.snapshot()[0]));
    let counts = &exports.focus_factory.counts;
    assert_eq!(counts.creates.load(Ordering::SeqCst), 1);
    assert_eq!(counts.exports.load(Ordering::SeqCst), 2);
}

#[test]
fn shared_logger_removal_keeps_vantage() {
    let exports = base_exports(handle_without_database(), NameList::holding(&[]).reader());
    let loggers = &exports.vantage_loggers;
    let env = &exports.environment;
    let (mut state, original) = shared_state(&exports, &Settings::default());
    let both = serde_json::from_str(r#"{"success_callback":["focus","vantage"]}"#).unwrap();
    state.sync_with_environment(Some(&both), env).unwrap();
    let has_focus = || {
        original.entries().iter().any(
            |(_, entry)| matches!(entry, CallbackEntry::Logger(id) if id.class_name == "focus"),
        )
    };
    assert!(has_focus());
    let first = loggers.snapshot();
    assert_eq!(first.len(), 1);
    let only = serde_json::from_str(r#"{"success_callback":["vantage"]}"#).unwrap();
    state.sync_with_environment(Some(&only), env).unwrap();
    assert!(!has_focus());
    assert!(loggers.has_registered_in(VantageCallbackList::Success));
    assert!(loggers.has_registered_in(VantageCallbackList::AsyncSuccess));
    assert!(Arc::ptr_eq(&first[0], &loggers.snapshot()[0]));
    state.sync_with_environment(None, env).unwrap();
    assert!(original.entries().is_empty());
    assert!(loggers.snapshot().is_empty());
}

#[test]
fn shared_registration_preserves_yaml_events() {
    let exports = base_exports(handle_without_database(), NameList::holding(&[]).reader());
    let mut settings = Settings::default();
    settings.success_callback.push("vantage".to_owned());
    let loggers = &exports.vantage_loggers;
    let env = &exports.environment;
    let (mut state, original) = shared_state(&exports, &settings);
    let yaml = loggers.snapshot();
    assert_eq!(yaml.len(), 1);
    let general = serde_json::from_str(r#"{"callbacks":["vantage"]}"#).unwrap();
    state.sync_with_environment(Some(&general), env).unwrap();
    assert!(!original.entries().is_empty());
    assert!(loggers.has_registered_in(VantageCallbackList::Failure));
    assert!(loggers.has_registered_in(VantageCallbackList::AsyncFailure));
    let invalid = JsonValue::Array(Vec::new());
    assert!(matches!(
        state.sync_with_environment(Some(&invalid), env),
        Err(DeploymentSyncError::NotAMapping {
            field: "litellm_settings"
        })
    ));
    assert!(loggers.has_registered_in(VantageCallbackList::Failure));
    state.sync_with_environment(None, env).unwrap();
    assert!(original.entries().is_empty());
    assert!(!loggers.has_registered_in(VantageCallbackList::Failure));
    assert!(!loggers.has_registered_in(VantageCallbackList::AsyncFailure));
    assert!(loggers.has_registered_in(VantageCallbackList::Success));
    assert!(loggers.has_registered_in(VantageCallbackList::AsyncSuccess));
    assert!(Arc::ptr_eq(&yaml[0], &loggers.snapshot()[0]));
}

#[test]
fn failed_vantage_keeps_handler() {
    let exports = base_exports(handle_without_database(), NameList::holding(&[]).reader());
    let (mut state, original) = shared_state(&exports, &Settings::default());
    let config = serde_json::from_str(
        r#"{"success_callback":["my_handler","vantage"],"failure_callback":["vantage"],"callbacks":["vantage"]}"#,
    )
    .unwrap();
    let invalid = environment_from(&[("FOCUS_CRON_OFFSET", "soon")]);
    state
        .sync_with_environment(Some(&config), &invalid)
        .unwrap();
    assert!(exports.vantage_loggers.snapshot().is_empty());
    assert_eq!(
        original.entries(),
        [(
            CallbackList::SuccessCallback,
            CallbackEntry::Name("my_handler".to_owned())
        )]
    );
    state.sync_with_environment(None, &invalid).unwrap();
    assert!(original.entries().is_empty());
}

#[test]
fn failed_yaml_logger_can_retry_on_sync() {
    let mut settings = Settings::default();
    settings.success_callback.push("vantage".to_owned());
    settings.max_callbacks = 100;
    let exports = base_exports(handle_without_database(), NameList::holding(&[]).reader());
    let loggers = &exports.vantage_loggers;
    let source = events(&exports, CallbackRegistry::new(100));
    let registry = Arc::clone(&source.registry);
    let lists: Arc<dyn CallbackLists> = Arc::new(RegistryCallbackLists::new(registry));
    let mut state = CallbackState::new(Arc::clone(&lists));
    let invalid = environment_from(&[("FOCUS_CRON_OFFSET", "soon")]);
    state.vantage = Some(bind(source, &settings, &invalid));
    assert!(loggers.snapshot().is_empty());
    let config = serde_json::from_str(r#"{"success_callback":["vantage"]}"#).unwrap();
    state
        .sync_with_environment(Some(&config), &invalid)
        .unwrap();
    assert!(loggers.snapshot().is_empty());
    assert!(lists.entries().is_empty());
    let corrected = environment_from(&[("FOCUS_CRON_OFFSET", "5")]);
    state
        .sync_with_environment(Some(&config), &corrected)
        .unwrap();
    assert!(loggers.has_registered_in(VantageCallbackList::Success));
    assert!(loggers.has_registered_in(VantageCallbackList::AsyncSuccess));
    let identity = loggers.snapshot()[0].registration_identity();
    assert!(matches!(
        lists.entries().as_slice(),
        [
            (CallbackList::SuccessCallback, CallbackEntry::Logger(first)),
            (CallbackList::AsyncSuccessCallback, CallbackEntry::Logger(second))
        ] if first == second && first.class_name == "vantage" && first.attributes == identity.attributes
    ));
    state.sync_with_environment(None, &corrected).unwrap();
    assert!(loggers.snapshot().is_empty());
    assert!(lists.entries().is_empty());
}

fn limited_state(limit: usize, exports: &TestExports, registry: CallbackRegistry) -> CallbackState {
    let mut settings = Settings::default();
    settings.max_callbacks = limit;
    let source = events(exports, registry);
    let lists = Arc::new(RegistryCallbackLists::new(Arc::clone(&source.registry)));
    let mut state = CallbackState::new(lists);
    state.vantage = Some(bind(source, &settings, &exports.environment));
    state
}

fn admitted_at(limit: usize, names: &str, registry: CallbackRegistry) -> [bool; 2] {
    let exports = base_exports(handle_without_database(), NameList::holding(&[]).reader());
    let mut state = limited_state(limit, &exports, registry);
    let config = serde_json::from_str(names).unwrap();
    let env = &exports.environment;
    state.sync_with_environment(Some(&config), env).unwrap();
    let loggers = &exports.vantage_loggers;
    [
        VantageCallbackList::Success,
        VantageCallbackList::AsyncSuccess,
    ]
    .map(|list| loggers.has_registered_in(list))
}

// LiteLLM keeps athina as a synchronous string and dynamodb as an asynchronous one, while a compatible logger takes both
#[test]
fn plain_success_names_hold_one_slot() {
    let resolved = || CallbackRegistry::new(100).with_resolver(Arc::new(TestResolver));
    let athina = r#"{"success_callback":["athina","vantage"]}"#;
    assert_eq!(admitted_at(1, athina, resolved()), [false, true]);
    assert_eq!(
        admitted_at(1, athina, CallbackRegistry::new(100)),
        [false, true]
    );
    let dynamodb = r#"{"success_callback":["dynamodb","vantage"]}"#;
    assert_eq!(admitted_at(1, dynamodb, resolved()), [true, false]);
    assert_eq!(
        admitted_at(1, dynamodb, CallbackRegistry::new(100)),
        [true, false]
    );
    // A general name outside the compatible set stays in litellm.callbacks and takes no event slot.
    let general = r#"{"callbacks":["athina","vantage"]}"#;
    assert_eq!(admitted_at(1, general, resolved()), [true, true]);
    let langfuse = r#"{"success_callback":["langfuse","vantage"]}"#;
    assert_eq!(admitted_at(1, langfuse, resolved()), [false, false]);
    // Before the resolver is installed a logger takes its slots only when LiteLLM would initialize it.
    assert_eq!(
        admitted_at(1, langfuse, CallbackRegistry::new(100)),
        [true, true]
    );
    let focus = r#"{"success_callback":["focus","vantage"]}"#;
    assert_eq!(
        admitted_at(1, focus, CallbackRegistry::new(100)),
        [false, false]
    );
    // An earlier plain name in the event lists does not count as the pending logger being built.
    let behind = r#"{"success_callback":["athina","focus","vantage"]}"#;
    assert_eq!(
        admitted_at(1, behind, CallbackRegistry::new(100)),
        [false, false]
    );
    let alone = r#"{"success_callback":["vantage"]}"#;
    assert_eq!(admitted_at(1, alone, resolved()), [true, true]);
}

// Trying the database logger removes the stranded YAML name from its synchronous list alone, and the undo restores it
#[test]
fn stranded_yaml_name_leaves_its_list() {
    let mut settings = Settings::default();
    settings.success_callback.push("vantage".to_owned());
    settings.max_callbacks = 1;
    let exports = base_exports(handle_without_database(), NameList::holding(&[]).reader());
    let source = events(&exports, CallbackRegistry::new(100));
    let registry = Arc::clone(&source.registry);
    let lists: Arc<dyn CallbackLists> = Arc::new(RegistryCallbackLists::new(registry));
    lists.add_name(CallbackList::SuccessCallback, "vantage");
    let mut state = CallbackState::new(Arc::clone(&lists));
    let invalid = environment_from(&[("FOCUS_CRON_OFFSET", "soon")]);
    state.vantage = Some(bind(source, &settings, &invalid));
    let config = serde_json::from_str(r#"{"success_callback":["my_handler","vantage"]}"#).unwrap();
    let corrected = environment_from(&[("FOCUS_CRON_OFFSET", "5")]);
    state
        .sync_with_environment(Some(&config), &corrected)
        .unwrap();
    let loggers = &exports.vantage_loggers;
    assert!(!loggers.has_registered_in(VantageCallbackList::Success));
    assert!(loggers.has_registered_in(VantageCallbackList::AsyncSuccess));
    let entries = lists.entries();
    let handler = CallbackEntry::Name("my_handler".to_owned());
    assert!(entries.contains(&(CallbackList::SuccessCallback, handler)));
    let synchronous = entries
        .iter()
        .filter(|(list, _)| *list == CallbackList::SuccessCallback);
    assert_eq!(synchronous.count(), 2);
    assert!(entries.iter().any(|(list, entry)| {
        *list == CallbackList::AsyncSuccessCallback && entry.class() == "vantage"
    }));
    state.sync_with_environment(None, &corrected).unwrap();
    let plain = CallbackEntry::Name("vantage".to_owned());
    assert_eq!(lists.entries(), [(CallbackList::SuccessCallback, plain)]);
}

// A database logger the registry cannot build yet still takes its slots when LiteLLM would initialize it
#[test]
fn pending_loggers_follow_the_environment() {
    let defaults = environment_from(&[]);
    let keyed = Pending {
        environment: &defaults,
        pointfive_key: true,
        slots: BTreeSet::new(),
    };
    assert!(keyed.initializes("focus"));
    assert!(keyed.initializes("pointfive"));
    assert!(keyed.initializes("otel"));
    assert!(keyed.initializes("cloudzero"));
    assert!(!keyed.initializes("openmeter"));
    assert!(!keyed.initializes("langfuse"));
    let changed = environment_from(&[
        ("LITELLM_OTEL_V2", "true"),
        ("FOCUS_CRON_OFFSET", "soon"),
        ("OPENMETER_API_KEY", "fixture"),
    ]);
    let unkeyed = Pending {
        environment: &changed,
        pointfive_key: false,
        slots: BTreeSet::new(),
    };
    assert!(unkeyed.initializes("otel"));
    assert!(unkeyed.initializes("openmeter"));
    assert!(!unkeyed.initializes("focus"));
    assert!(!unkeyed.initializes("pointfive"));
    assert!(!unkeyed.initializes("langfuse"));
    let blank = environment_from(&[("OPENMETER_API_KEY", "")]);
    let empty = Pending {
        environment: &blank,
        pointfive_key: false,
        slots: BTreeSet::new(),
    };
    assert!(!empty.initializes("openmeter"));
}

// Two settings naming one pending logger reserve its slots once, and a kept registration holds them across syncs until it goes
#[test]
fn pending_reservations_follow_registrations() {
    let overlap = base_exports(handle_without_database(), NameList::holding(&[]).reader());
    let keyed = environment_from(&[("POINTFIVE_API_KEY", "fixture")]);
    let shared_loggers = &overlap.vantage_loggers;
    let mut shared = limited_state(2, &overlap, CallbackRegistry::new(100));
    let overlapping = serde_json::from_str(
        r#"{"success_callback":["pointfive"],"callbacks":["pointfive","vantage"]}"#,
    )
    .unwrap();
    shared
        .sync_with_environment(Some(&overlapping), &keyed)
        .unwrap();
    assert!(shared_loggers.has_registered_in(VantageCallbackList::Success));
    assert!(shared_loggers.has_registered_in(VantageCallbackList::AsyncFailure));
    let exports = base_exports(handle_without_database(), NameList::holding(&[]).reader());
    let loggers = &exports.vantage_loggers;
    let mut state = limited_state(1, &exports, CallbackRegistry::new(100));
    let first = serde_json::from_str(r#"{"success_callback":["pointfive","vantage"]}"#).unwrap();
    state.sync_with_environment(Some(&first), &keyed).unwrap();
    assert!(loggers.snapshot().is_empty());
    let reordered =
        serde_json::from_str(r#"{"success_callback":["vantage","pointfive"]}"#).unwrap();
    state
        .sync_with_environment(Some(&reordered), &keyed)
        .unwrap();
    assert!(loggers.snapshot().is_empty());
    let alone = serde_json::from_str(r#"{"success_callback":["vantage"]}"#).unwrap();
    state.sync_with_environment(Some(&alone), &keyed).unwrap();
    assert!(loggers.has_registered_in(VantageCallbackList::Success));
    assert!(loggers.has_registered_in(VantageCallbackList::AsyncSuccess));
}

// pointfive_params.api_key wins over POINTFIVE_API_KEY, and an empty value counts as unset
#[test]
fn pointfive_key_reads_params_then_environment() {
    let none = environment_from(&[]);
    let fallback = environment_from(&[("POINTFIVE_API_KEY", "fallback")]);
    let secret = environment_from(&[("SECRET", "key"), ("POINTFIVE_API_KEY", "")]);
    let literal: JsonValue =
        serde_json::from_str(r#"{"pointfive_params":{"api_key":"key"}}"#).unwrap();
    let empty: JsonValue = serde_json::from_str(r#"{"pointfive_params":{"api_key":""}}"#).unwrap();
    let reference: JsonValue =
        serde_json::from_str(r#"{"pointfive_params":{"api_key":"os.environ/SECRET"}}"#).unwrap();
    assert!(!pointfive_key(None, &none));
    assert!(pointfive_key(None, &fallback));
    assert!(!pointfive_key(None, &secret));
    assert!(pointfive_key(Some(&literal), &none));
    assert!(pointfive_key(Some(&empty), &fallback));
    assert!(!pointfive_key(Some(&empty), &none));
    assert!(pointfive_key(Some(&reference), &secret));
    assert!(!pointfive_key(Some(&reference), &none));
    assert!(pointfive_key(Some(&reference), &fallback));
}

// logging_callback_manager.py:151-163 refuses the YAML name itself at a zero limit
#[test]
fn zero_limit_refuses_yaml_logger() {
    let exports = base_exports(handle_without_database(), NameList::holding(&[]).reader());
    let mut settings = Settings::default();
    settings.success_callback.push("vantage".to_owned());
    let env = &exports.environment;
    let _refused = bind(events(&exports, CallbackRegistry::new(0)), &settings, env);
    assert!(exports.vantage_loggers.snapshot().is_empty());
    settings.max_callbacks = 1;
    let _admitted = bind(events(&exports, CallbackRegistry::new(1)), &settings, env);
    let loggers = &exports.vantage_loggers;
    assert!(loggers.has_registered_in(VantageCallbackList::Success));
    assert!(loggers.has_registered_in(VantageCallbackList::AsyncSuccess));
}

fn register_logger(registry: &mut CallbackRegistry, name: CallbackName, list: RegistryList) {
    let identity = CallbackIdentity {
        class_name: name.as_str().to_owned(),
        attributes: IndexMap::new(),
    };
    let sink = CallbackSink::Logger(Arc::new(TestLogger(name)));
    let _registered = registry.register(identity, sink, list);
}

// Like _ProxyDBLogger, the general logger also sits in the success list, and a general Vantage logger is the one being placed
fn general_registry() -> CallbackRegistry {
    let mut registry = CallbackRegistry::new(100);
    register_logger(
        &mut registry,
        CallbackName::Langfuse,
        RegistryList::Callbacks,
    );
    register_logger(&mut registry, CallbackName::Langfuse, RegistryList::Success);
    register_logger(
        &mut registry,
        CallbackName::Vantage,
        RegistryList::Callbacks,
    );
    registry
}

// Every general logger fans into all four event lists and counts once in each
#[test]
fn general_loggers_fill_event_slots() {
    let alone = r#"{"success_callback":["vantage"]}"#;
    assert_eq!(admitted_at(1, alone, general_registry()), [false, false]);
    assert_eq!(admitted_at(2, alone, general_registry()), [true, true]);
}

fn bound_lists(callbacks: &[&str], success: &[&str], failure: &[&str], limit: usize) -> [bool; 5] {
    let exports = base_exports(handle_without_database(), NameList::holding(&[]).reader());
    let owned = |names: &[&str]| names.iter().map(|name| (*name).to_owned()).collect();
    let mut settings = Settings::default();
    settings.max_callbacks = limit;
    settings.callbacks = owned(callbacks);
    settings.success_callback = owned(success);
    settings.failure_callback = owned(failure);
    let source = events(&exports, CallbackRegistry::new(100));
    let _registration = bind(source, &settings, &exports.environment);
    let loggers = &exports.vantage_loggers;
    [
        VantageCallbackList::Callbacks,
        VantageCallbackList::Success,
        VantageCallbackList::AsyncSuccess,
        VantageCallbackList::Failure,
        VantageCallbackList::AsyncFailure,
    ]
    .map(|list| loggers.has_registered_in(list))
}

// A YAML event name joins its lists only below the limit, and a general YAML logger fans into the room the budget limiter, earlier loggers and event names leave
#[test]
fn yaml_lists_follow_their_room() {
    let late = bound_lists(&[], &["my_handler", "vantage"], &["vantage"], 1);
    assert_eq!(late, [false, false, false, true, true]);
    let general = bound_lists(&["vantage"], &[], &[], 1);
    assert_eq!(general, [true, false, false, false, false]);
    assert_eq!(bound_lists(&["vantage"], &[], &[], 2), [true; 5]);
    let crowded = bound_lists(&["my_handler", "vantage"], &["a", "b"], &[], 3);
    assert_eq!(crowded, [true, false, true, true, true]);
}

// A stranded YAML name holds its synchronous slot until the first database try removes it, and general loggers fill only the room it leaves
#[test]
fn stranded_name_holds_its_slot_once() {
    let mut settings = Settings::default();
    settings.failure_callback.push("vantage".to_owned());
    settings.max_callbacks = 1;
    let exports = base_exports(handle_without_database(), NameList::holding(&[]).reader());
    let source = events(&exports, general_registry());
    let lists = Arc::new(RegistryCallbackLists::new(Arc::clone(&source.registry)));
    let mut state = CallbackState::new(lists);
    let invalid = environment_from(&[("FOCUS_CRON_OFFSET", "soon")]);
    state.vantage = Some(bind(source, &settings, &invalid));
    let config = serde_json::from_str(r#"{"failure_callback":["vantage"]}"#).unwrap();
    let corrected = environment_from(&[("FOCUS_CRON_OFFSET", "5")]);
    state
        .sync_with_environment(Some(&config), &corrected)
        .unwrap();
    let loggers = &exports.vantage_loggers;
    assert!(loggers.snapshot().is_empty());
    state
        .sync_with_environment(Some(&config), &corrected)
        .unwrap();
    assert!(loggers.has_registered_in(VantageCallbackList::Failure));
    assert!(!loggers.has_registered_in(VantageCallbackList::AsyncFailure));
}

// A database Vantage logger decides its lists again when its setting changes, and leaves the lists that lost their room
#[test]
fn owned_events_decide_again() {
    let exports = base_exports(handle_without_database(), NameList::holding(&[]).reader());
    let mut state = limited_state(1, &exports, CallbackRegistry::new(100));
    let env = &exports.environment;
    let general = serde_json::from_str(r#"{"callbacks":["vantage"]}"#).unwrap();
    state.sync_with_environment(Some(&general), env).unwrap();
    let loggers = &exports.vantage_loggers;
    assert!(loggers.has_registered_in(VantageCallbackList::Failure));
    assert!(loggers.has_registered_in(VantageCallbackList::AsyncSuccess));
    let behind = serde_json::from_str(r#"{"failure_callback":["focus","vantage"]}"#).unwrap();
    state.sync_with_environment(Some(&behind), env).unwrap();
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
    bind_yaml(&exports).await;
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
    bind_yaml(&exports).await;
    assert!(exports.vantage_loggers.snapshot().is_empty());
    assert!(exports.job(SpendExportKind::Vantage).await.is_none());
    names.set(&["vantage"]);
    bind_yaml(&exports).await;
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
    bind_yaml(&exports).await;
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
    bind_yaml(&exports).await;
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
