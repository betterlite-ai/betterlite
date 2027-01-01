#![cfg(test)]

use std::sync::{Arc, RwLock};

use betterlite_config::sections::logging_privacy::Settings;
use betterlite_logging::callback_logger::CallbackLogger;
use betterlite_logging::clickhouse::clickhouse_logging::context::LensAnalysis;
use betterlite_logging::logging_privacy::PrivacySource;
use betterlite_logging::registry::CallbackRegistry;
use betterlite_logging::registry::phases::{CallbackList, CallbackPhase};
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio_util::task::TaskTracker;

use super::error::TraceLifecycleError;
use super::ports::ReceiverHandle as _;
use super::session::Started;
use super::spend_logger::{CALLBACK_NAME, ClickHouseSpendLoggers};
use super::start;

mod support;

use support::{
    BuildBehavior, FailingLoggerError, FailingLoggers, FakeFactory, FakeReceiver,
    FakeReceiverError, RecordingStorage, StartBehavior, assert_only_identity, capture_log, event,
    event_with_session, log_text, register_operator, setup, spend_loggers, spend_settings,
};

async fn start_tracing(
    factory: &FakeFactory,
    registry: &RwLock<CallbackRegistry>,
) -> Option<Started<FakeReceiver>> {
    let loggers = spend_loggers(spend_settings(10, 3));
    start(true, factory, &loggers, registry).await.unwrap()
}

fn phase_loggers(
    registry: &RwLock<CallbackRegistry>,
    phase: CallbackPhase,
) -> Vec<Arc<dyn CallbackLogger>> {
    registry.read().unwrap().loggers(phase)
}

fn started_loggers(
    registry: &RwLock<CallbackRegistry>,
    phase: CallbackPhase,
) -> Arc<dyn CallbackLogger> {
    phase_loggers(registry, phase)
        .first()
        .cloned()
        .expect("the started lifecycle registers its spend logger")
}

#[tokio::test]
async fn disabled_never_builds() {
    let (factory, _storage, registry) = setup();
    let loggers = spend_loggers(spend_settings(10, 3));
    let started = start(false, &factory, &loggers, &registry).await.unwrap();
    assert!(started.is_none());
    assert_eq!(factory.build_count(), 0);
    assert!(phase_loggers(&registry, CallbackPhase::Success).is_empty());
}

#[tokio::test]
async fn factory_missing_setting() {
    let (log, guard) = capture_log();
    let (factory, _storage, registry) = setup();
    let failing = factory.with_build(BuildBehavior::MissingSetting);
    let started = start_tracing(&failing, &registry).await;
    assert!(started.is_none());
    assert_eq!(failing.build_count(), 1);
    assert_eq!(failing.start_count(), 0);
    assert!(phase_loggers(&registry, CallbackPhase::Success).is_empty());
    drop(guard);
    let text = log_text(&log);
    assert!(text.contains("Agent tracing unavailable"));
    assert!(text.contains("CLICKHOUSE_URL"));
    assert!(!text.contains("Agent tracing enabled"));
}

#[tokio::test]
async fn schema_io_failure() {
    let (log, guard) = capture_log();
    let (factory, _storage, registry) = setup();
    let broken = factory.with_start(StartBehavior::Io);
    let started = start_tracing(&broken, &registry).await;
    assert!(started.is_none());
    assert_eq!(broken.start_count(), 1);
    assert!(phase_loggers(&registry, CallbackPhase::Success).is_empty());
    assert!(phase_loggers(&registry, CallbackPhase::Failure).is_empty());
    drop(guard);
    let text = log_text(&log);
    assert!(text.contains("Agent tracing unavailable"));
    assert!(text.contains("schema setup failed"));
    assert!(!text.contains("Agent tracing enabled"));
}

#[tokio::test]
async fn start_runtime_failure() {
    let (log, guard) = capture_log();
    let (factory, _storage, registry) = setup();
    let broken = factory.with_start(StartBehavior::Runtime);
    let started = start_tracing(&broken, &registry).await;
    assert!(started.is_none());
    assert_eq!(broken.start_count(), 1);
    assert!(phase_loggers(&registry, CallbackPhase::Success).is_empty());
    drop(guard);
    let text = log_text(&log);
    assert!(text.contains("Agent tracing unavailable"));
    assert!(text.contains("the ingest semaphore is closed"));
}

#[tokio::test]
async fn invalid_start_value() {
    let (log, guard) = capture_log();
    let (factory, _storage, registry) = setup();
    let broken = factory.with_start(StartBehavior::InvalidValue);
    let started = start_tracing(&broken, &registry).await;
    assert!(started.is_none());
    assert_eq!(broken.start_count(), 1);
    assert!(phase_loggers(&registry, CallbackPhase::Success).is_empty());
    drop(guard);
    let text = log_text(&log);
    assert!(text.contains("Agent tracing unavailable"));
    assert!(text.contains("the concurrency limit is negative"));
}

#[tokio::test]
async fn unexpected_error_propagates() {
    let (factory, _storage, registry) = setup();
    let broken = factory.with_build(BuildBehavior::Unexpected);
    let loggers = spend_loggers(spend_settings(10, 3));
    let error = start(true, &broken, &loggers, &registry)
        .await
        .err()
        .unwrap();
    assert!(matches!(
        error,
        TraceLifecycleError::Receiver {
            source: FakeReceiverError::Unexpected
        }
    ));
    assert!(phase_loggers(&registry, CallbackPhase::Success).is_empty());
}

#[tokio::test]
async fn logger_build_error_propagates() {
    let (factory, _storage, registry) = setup();
    let error = start(true, &factory, &FailingLoggers, &registry)
        .await
        .err()
        .unwrap();
    assert!(matches!(
        error,
        TraceLifecycleError::SpendLogger {
            source: FailingLoggerError
        }
    ));
    assert_eq!(factory.start_count(), 1);
    assert!(phase_loggers(&registry, CallbackPhase::Success).is_empty());
    assert!(phase_loggers(&registry, CallbackPhase::Failure).is_empty());
}

#[tokio::test(start_paused = true)]
async fn shared_storage_identity() {
    let (factory, storage, registry) = setup();
    let started = start_tracing(&factory, &registry)
        .await
        .expect("the lifecycle starts");
    assert_eq!(factory.build_count(), 1);
    assert_eq!(factory.start_count(), 1);
    assert!(Arc::ptr_eq(&started.receiver.storage(), &storage));
    let logger = started_loggers(&registry, CallbackPhase::Success);
    logger
        .async_log_success_event(event("completion", "success"))
        .await
        .unwrap();
    drop(logger);
    started.session.close(&registry).await;
    let insertions = storage.insertions();
    assert_eq!(insertions.len(), 1);
    assert_eq!(insertions[0].table, "spend_logs");
    assert_eq!(insertions[0].rows.len(), 1);
    assert_eq!(insertions[0].rows[0].request_id, "chatcmpl-1");
}

#[tokio::test(start_paused = true)]
async fn five_lists_same_instance() {
    let (factory, _storage, registry) = setup();
    let started = start_tracing(&factory, &registry)
        .await
        .expect("the lifecycle starts");
    let success = phase_loggers(&registry, CallbackPhase::Success);
    let failure = phase_loggers(&registry, CallbackPhase::Failure);
    let stream = phase_loggers(&registry, CallbackPhase::Stream);
    assert_eq!(success.len(), 1);
    assert_eq!(failure.len(), 1);
    assert_eq!(stream.len(), 1);
    assert!(Arc::ptr_eq(&success[0], &failure[0]));
    assert!(Arc::ptr_eq(&success[0], &stream[0]));
    assert_eq!(success[0].callback_name(), CALLBACK_NAME);
    assert_only_identity(&registry, &[CallbackList::Callbacks], CALLBACK_NAME);
    assert_only_identity(&registry, &[CallbackList::Success], CALLBACK_NAME);
    assert_only_identity(&registry, &[CallbackList::Failure], CALLBACK_NAME);
    started.session.close(&registry).await;
}

#[tokio::test(start_paused = true)]
async fn full_callbacks_list_keeps_the_phase_lists() {
    let storage = Arc::new(RecordingStorage::default());
    let factory = FakeFactory::new(Arc::clone(&storage));
    let registry = RwLock::new(CallbackRegistry::new(1));
    register_operator(&registry, &[CallbackList::Callbacks]);
    let started = start_tracing(&factory, &registry)
        .await
        .expect("a full callbacks list does not fail startup");
    assert_only_identity(&registry, &[CallbackList::Callbacks], "clickhouse");
    assert_only_identity(&registry, &[CallbackList::Success], CALLBACK_NAME);
    assert_only_identity(&registry, &[CallbackList::Failure], CALLBACK_NAME);
    let success = phase_loggers(&registry, CallbackPhase::Success);
    let failure = phase_loggers(&registry, CallbackPhase::Failure);
    assert_eq!(success.len(), 2);
    assert_eq!(failure.len(), 2);
    let spend = success
        .iter()
        .find(|logger| logger.callback_name() == CALLBACK_NAME)
        .cloned()
        .expect("the spend logger answers the success phase");
    assert!(
        failure
            .iter()
            .any(|logger| logger.callback_name() == CALLBACK_NAME)
    );
    spend
        .async_log_success_event(event("completion", "success"))
        .await
        .unwrap();
    started.session.close(&registry).await;
    assert_eq!(storage.insertions().len(), 1);
}

#[tokio::test(start_paused = true)]
async fn full_list_keeps_prior_entries() {
    let storage = Arc::new(RecordingStorage::default());
    let factory = FakeFactory::new(Arc::clone(&storage));
    let registry = RwLock::new(CallbackRegistry::new(1));
    register_operator(&registry, &[CallbackList::Success]);
    let (log, guard) = capture_log();
    let started = start_tracing(&factory, &registry)
        .await
        .expect("a full list does not fail startup");
    drop(guard);
    assert!(log_text(&log).contains("at capacity"));
    assert_only_identity(&registry, &[CallbackList::Success], "clickhouse");
    assert_only_identity(&registry, &[CallbackList::Failure], CALLBACK_NAME);
    let callbacks = registry
        .read()
        .unwrap()
        .list_identities(CallbackList::Callbacks)
        .len();
    assert_eq!(callbacks, 1);
    started.session.close(&registry).await;
    assert_only_identity(&registry, &[CallbackList::Success], "clickhouse");
    assert_eq!(
        phase_loggers(&registry, CallbackPhase::Success)[0].callback_name(),
        "clickhouse"
    );
}

#[tokio::test(start_paused = true)]
async fn failure_event_is_logged() {
    let (factory, storage, registry) = setup();
    let started = start_tracing(&factory, &registry)
        .await
        .expect("the lifecycle starts");
    let logger = started_loggers(&registry, CallbackPhase::Failure);
    logger
        .async_log_failure_event(event("acompletion", "failure"))
        .await
        .unwrap();
    drop(logger);
    started.session.close(&registry).await;
    let insertions = storage.insertions();
    assert_eq!(insertions.len(), 1);
    assert_eq!(insertions[0].rows.len(), 1);
    assert_eq!(insertions[0].rows[0].status, "failure");
    assert_eq!(insertions[0].rows[0].call_type, "acompletion");
    assert_eq!(insertions[0].rows[0].request_id, "chatcmpl-1");
}

#[tokio::test(start_paused = true)]
async fn session_id_falls_back_to_the_payload_trace_id() {
    let (factory, storage, registry) = setup();
    let started = start_tracing(&factory, &registry)
        .await
        .expect("the lifecycle starts");
    let logger = started_loggers(&registry, CallbackPhase::Success);
    logger
        .async_log_success_event(event_with_session("", "t1", "s2"))
        .await
        .unwrap();
    drop(logger);
    started.session.close(&registry).await;
    let insertions = storage.insertions();
    assert_eq!(insertions.len(), 1);
    assert_eq!(insertions[0].rows[0].session_id, "t1");
}

#[tokio::test(start_paused = true)]
async fn trace_ingest_event_is_not_logged() {
    let (factory, storage, registry) = setup();
    let started = start_tracing(&factory, &registry)
        .await
        .expect("the lifecycle starts");
    let logger = started_loggers(&registry, CallbackPhase::Success);
    logger
        .async_log_success_event(event("/v1/traces/span", "success"))
        .await
        .unwrap();
    drop(logger);
    started.session.close(&registry).await;
    assert!(storage.insertions().is_empty());
}

#[tokio::test(start_paused = true)]
async fn unrelated_logger_survives() {
    let (factory, _storage, registry) = setup();
    register_operator(
        &registry,
        &[
            CallbackList::Callbacks,
            CallbackList::Success,
            CallbackList::Failure,
        ],
    );
    let started = start_tracing(&factory, &registry)
        .await
        .expect("the lifecycle starts");
    started.session.close(&registry).await;
    assert_only_identity(
        &registry,
        &[
            CallbackList::Callbacks,
            CallbackList::Success,
            CallbackList::Failure,
        ],
        "clickhouse",
    );
    let loggers = phase_loggers(&registry, CallbackPhase::Success);
    assert_eq!(loggers.len(), 1);
    assert_eq!(loggers[0].callback_name(), "clickhouse");
}

#[tokio::test(start_paused = true)]
async fn unregister_before_flush() {
    let (factory, storage, registry) = setup();
    let started = start_tracing(&factory, &registry)
        .await
        .expect("the lifecycle starts");
    let logger = started_loggers(&registry, CallbackPhase::Failure);
    storage.watch_strong_count(&logger);
    logger
        .async_log_success_event(event("completion", "success"))
        .await
        .unwrap();
    drop(logger);
    started.session.close(&registry).await;
    assert_eq!(storage.probe_counts(), vec![1]);
    assert_eq!(storage.insertions().len(), 1);
    assert!(phase_loggers(&registry, CallbackPhase::Success).is_empty());
    assert!(phase_loggers(&registry, CallbackPhase::Failure).is_empty());
}

#[tokio::test(start_paused = true)]
async fn exceptional_exit_flushes() {
    let (factory, storage, registry) = setup();
    let started = start_tracing(&factory, &registry)
        .await
        .expect("the lifecycle starts");
    let logger = started_loggers(&registry, CallbackPhase::Failure);
    storage.fail_inserts(1);
    logger
        .async_log_failure_event(event("completion", "failure"))
        .await
        .unwrap();
    drop(logger);
    started.session.close(&registry).await;
    assert_eq!(storage.attempts(), 2);
    assert_eq!(storage.insertions().len(), 1);
    assert!(phase_loggers(&registry, CallbackPhase::Success).is_empty());
}

#[tokio::test]
async fn enabled_is_logged_after_registration() {
    let (log, guard) = capture_log();
    let (factory, _storage, registry) = setup();
    let started = start_tracing(&factory, &registry)
        .await
        .expect("the lifecycle starts");
    drop(guard);
    assert!(log_text(&log).contains("Agent tracing enabled (store=clickhouse)"));
    started.session.close(&registry).await;
}

#[tokio::test]
async fn disabled_logs_nothing() {
    let (log, guard) = capture_log();
    let (factory, _storage, registry) = setup();
    let loggers = spend_loggers(spend_settings(10, 3));
    let started = start(false, &factory, &loggers, &registry).await.unwrap();
    assert!(started.is_none());
    drop(guard);
    assert!(!log_text(&log).contains("Agent tracing enabled"));
}

#[derive(Default)]
struct PrivacyReads(AtomicUsize);

impl PrivacySource for PrivacyReads {
    fn current(&self) -> Settings {
        Settings {
            turn_off_message_logging: self.0.fetch_add(1, Ordering::SeqCst) == 0,
            redact_user_api_key_info: false,
        }
    }
}

#[tokio::test(start_paused = true)]
async fn global_turn_off_redacts() {
    let (factory, storage, registry) = setup();
    let reads = Arc::new(PrivacyReads::default());
    let mut loggers = spend_loggers(spend_settings(10, 3));
    loggers.privacy = Arc::<PrivacyReads>::clone(&reads);
    let started = start(true, &factory, &loggers, &registry)
        .await
        .unwrap()
        .unwrap();
    let logger = started_loggers(&registry, CallbackPhase::Success);
    assert_eq!(reads.0.load(Ordering::SeqCst), 0);
    logger
        .async_log_failure_event(event("acompletion", "failure"))
        .await
        .unwrap();
    assert_eq!(reads.0.load(Ordering::SeqCst), 1);
    logger
        .async_log_success_event(event("completion", "success"))
        .await
        .unwrap();
    assert_eq!(reads.0.load(Ordering::SeqCst), 2);
    drop(logger);
    started.session.close(&registry).await;
    let insertions = storage.insertions();
    assert_eq!(insertions.len(), 1);
    let rows = &insertions[0].rows;
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].status, "failure");
    assert_eq!(rows[0].messages, "");
    assert_eq!(rows[0].response, "");
    assert_eq!(rows[1].status, "success");
    assert!(rows[1].messages.contains("the secret prompt"));
    assert!(rows[1].response.contains("the private answer"));
}

#[tokio::test(start_paused = true)]
async fn lens_scope_marks_the_row() {
    let (factory, storage, registry) = setup();
    let lens = LensAnalysis::default();
    let loggers = ClickHouseSpendLoggers {
        settings: spend_settings(10, 3),
        tasks: TaskTracker::new(),
        lens: lens.clone(),
        privacy: Arc::new(Settings::default()),
    };
    let started = start(true, &factory, &loggers, &registry)
        .await
        .expect("the lifecycle starts")
        .expect("the lifecycle keeps its receiver");
    let logger = started_loggers(&registry, CallbackPhase::Success);
    let scope = lens.lens_analysis();
    logger
        .async_log_success_event(event("completion", "success"))
        .await
        .unwrap();
    drop(scope);
    drop(logger);
    started.session.close(&registry).await;
    let insertions = storage.insertions();
    assert_eq!(insertions.len(), 1);
    assert!(
        insertions[0].rows[0]
            .metadata
            .contains(r#""litellm_lens_internal":true"#)
    );
}
