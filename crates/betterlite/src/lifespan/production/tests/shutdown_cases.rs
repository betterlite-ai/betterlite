use std::collections::BTreeMap;
use std::error::Error;
use std::future::pending;
use std::sync::mpsc::sync_channel;
use std::sync::{Arc, Mutex};
use std::thread::Builder;
use std::time::Duration;

use async_trait::async_trait;
use betterlite_auth::jwt_claims::handler::JwtHandler;
use betterlite_config::audit::Settings as AuditSettings;
use betterlite_config::sections::settings::JsonValue;
use betterlite_config::types::Config;
use betterlite_db::gateway_request_tracking::gateway_request_accumulator::GatewayRequestAccumulator;
use betterlite_db::redis_spend::log_row::SpendLogRow;
use betterlite_db::spend_flush::redis::jobs::SPEND_JOB_RETRIES;
use betterlite_db::spend_queues::entity::SpendAmount;
use betterlite_db::spend_writer::accounting::{SpendAccounting, SpendAccountingAdmission as _};
use betterlite_logging::audit::callbacks::{
    AuditLoggerBuildError, DedicatedAuditLoggerBuilder, NamedAuditCallbacks,
};
use betterlite_logging::audit::delivery::AuditDelivery;
use betterlite_logging::callback_logger::CallbackLogger;
use betterlite_logging::callback_logger::resolver::LoggerResolver;
use betterlite_logging::registry::error::RegistryError;
use betterlite_logging::worker::{LoggingWorker, WorkerSettings};
use betterlite_server::spend::runtime::SpendRuntime;
use betterlite_server_base::audit_events::enums::{AuditAction, AuditTable};
use betterlite_server_base::audit_events::record::AuditLogRecord;
use betterlite_server_base::audit_events::sink::{
    AuditLogRepository, AuditRepositoryError, SystemAuditClock,
};
use betterlite_server_management::audit::service::{
    AuditService, AuditServiceDeps, AuditSubmission,
};
use betterlite_server_ops::database_startup::native::Running;
use chrono::DateTime;
use rust_decimal::Decimal;
use tokio::sync::{Mutex as AsyncMutex, Semaphore, watch};
use tokio::task::{JoinSet, yield_now};
use tokio::time::Instant;
use tokio::time::error::Elapsed;
use tokio::time::timeout;

use super::doubles::{RecordingLogs, RecordingPass, test_shutdown};
use super::support::{
    active_registry, add_refresh_job, cache_runtime, cache_tracker, capture_logs, detached_startup,
    empty_handle, empty_running, environment_map, load_config, scheduler, shutdown_state,
    spend_runtime,
};
use crate::background_jobs::bodies::ports::{SpendFlushPassPort, SpendLogsPort};
use crate::background_jobs::{MODEL_INFO_REFRESH_JOB_ID, ModelInfoRefresh};
use crate::db_config_overlay::environ::Workers;
use crate::job_scheduler::SchedulerState;
use crate::lifespan::ports::{Env, ModelInfoRefreshRequest, ShutdownSteps as _, StartupSteps as _};
use crate::lifespan::production::ProductionStartup;
use crate::lifespan::production::shutdown::ProductionShutdown;
use crate::lifespan::production::shutdown_ports::GatewayFlushFailure;

fn chain_contains(error: &(dyn Error + 'static), needle: &str) -> bool {
    let mut current: Option<&(dyn Error + 'static)> = Some(error);
    while let Some(item) = current {
        if item.to_string().contains(needle) {
            return true;
        }
        current = item.source();
    }
    false
}

async fn remove_job_from_scheduler(
    shutdown: &ProductionShutdown,
    proxy: &mut ModelInfoRefresh,
    pause: bool,
) {
    let mut proxy_scheduler = scheduler();
    add_refresh_job(&mut proxy_scheduler);
    proxy_scheduler.start();
    if pause {
        proxy_scheduler.pause();
    }
    let locked = AsyncMutex::new(proxy_scheduler);
    shutdown
        .remove_info_job(proxy, Some(&locked))
        .await
        .unwrap();
    let held = locked.lock().await;
    if pause {
        assert!(held.get_job(MODEL_INFO_REFRESH_JOB_ID).is_some());
    } else {
        assert!(held.get_job(MODEL_INFO_REFRESH_JOB_ID).is_none());
        assert_eq!(held.state(), SchedulerState::Running);
    }
}

async fn private_refresh(
    startup: &ProductionStartup,
    config: &Config,
    env: &Env,
) -> ModelInfoRefresh {
    let settings = startup.general_settings_store(config);
    startup
        .model_info_refresh(ModelInfoRefreshRequest {
            config,
            env,
            refresh: None,
            scheduler: None,
            general_settings: settings,
        })
        .await
        .unwrap()
}

async fn remove_job_from_private_schedulers(shutdown: &ProductionShutdown) {
    let startup = detached_startup();
    let config = load_config("", &[]);
    let env = environment_map(&[]);
    let mut private = private_refresh(&startup, &config, &env).await;
    shutdown.remove_info_job(&mut private, None).await.unwrap();
    let ModelInfoRefresh::Private(scheduler) = private else {
        panic!("the default refresh owns a private scheduler");
    };
    assert_eq!(scheduler.state(), SchedulerState::Stopped);
    assert!(scheduler.get_job(MODEL_INFO_REFRESH_JOB_ID).is_none());
    let stopped = private_refresh(&startup, &config, &env).await;
    let ModelInfoRefresh::Private(mut stopped_scheduler) = stopped else {
        panic!("the default refresh owns a private scheduler");
    };
    stopped_scheduler.shutdown();
    let mut stopped_refresh = ModelInfoRefresh::Private(stopped_scheduler);
    shutdown
        .remove_info_job(&mut stopped_refresh, None)
        .await
        .unwrap();
    let ModelInfoRefresh::Private(final_scheduler) = stopped_refresh else {
        panic!("the refresh still owns its stopped scheduler");
    };
    assert_eq!(final_scheduler.state(), SchedulerState::Stopped);
}

#[tokio::test]
async fn remove_model_info_job_handles_each_refresh_kind() {
    let shutdown = test_shutdown();
    let mut disabled = ModelInfoRefresh::Disabled;
    shutdown.remove_info_job(&mut disabled, None).await.unwrap();
    let mut proxy = ModelInfoRefresh::Proxy;
    shutdown.remove_info_job(&mut proxy, None).await.unwrap();
    remove_job_from_scheduler(&shutdown, &mut proxy, false).await;
    remove_job_from_scheduler(&shutdown, &mut proxy, true).await;
    remove_job_from_private_schedulers(&shutdown).await;
}

#[tokio::test]
async fn pause_scheduled_jobs_pauses_only_a_running_scheduler() {
    let shutdown = test_shutdown();
    shutdown.pause_scheduled_jobs(None).await.unwrap();
    let stopped = AsyncMutex::new(scheduler());
    shutdown.pause_scheduled_jobs(Some(&stopped)).await.unwrap();
    assert_eq!(stopped.lock().await.state(), SchedulerState::Stopped);
    let mut started = scheduler();
    started.start();
    let running = AsyncMutex::new(started);
    shutdown.pause_scheduled_jobs(Some(&running)).await.unwrap();
    assert_eq!(running.lock().await.state(), SchedulerState::Paused);
}

#[tokio::test]
async fn start_shutdown_is_idempotent_and_wait_for_drain_returns() {
    let shutdown = test_shutdown();
    let state = shutdown_state();
    assert!(!state.is_shutting_down());
    let (logs, guard) = capture_logs();
    shutdown.start_shutdown(&state).await.unwrap();
    shutdown.start_shutdown(&state).await.unwrap();
    assert!(state.is_shutting_down());
    shutdown.wait_for_drain(&state).await.unwrap();
    drop(guard);
    let text = logs.contents();
    assert!(text.contains("graceful_shutdown_started in_flight_requests=0"));
    assert_eq!(text.matches("graceful_shutdown_started").count(), 1);
    assert!(text.contains("graceful_shutdown_complete"));
}

#[tokio::test]
async fn stop_in_flight_jobs_parses_timeouts_and_stops_a_running_scheduler() {
    let shutdown = test_shutdown();
    let invalid = environment_map(&[
        ("SCHEDULED_JOB_SHUTDOWN_FINISH_TIMEOUT_SECONDS", "bad"),
        ("SCHEDULED_JOB_SHUTDOWN_CANCEL_TIMEOUT_SECONDS", "bad"),
    ]);
    shutdown.stop_in_flight_jobs(None, &invalid).await.unwrap();
    let mut started = scheduler();
    started.start();
    let running = AsyncMutex::new(started);
    let error = shutdown
        .stop_in_flight_jobs(Some(&running), &invalid)
        .await
        .expect_err("invalid timeouts are rejected");
    assert_eq!(error.step, "stop_in_flight_jobs");
    assert_eq!(running.lock().await.state(), SchedulerState::Running);
    let zeros = environment_map(&[
        ("SCHEDULED_JOB_SHUTDOWN_FINISH_TIMEOUT_SECONDS", "0"),
        ("SCHEDULED_JOB_SHUTDOWN_CANCEL_TIMEOUT_SECONDS", "0"),
    ]);
    shutdown
        .stop_in_flight_jobs(Some(&running), &zeros)
        .await
        .unwrap();
    assert_eq!(running.lock().await.state(), SchedulerState::Stopped);
}

#[tokio::test]
async fn flush_spend_counters_selects_the_configured_pass() {
    let redis = Arc::new(RecordingPass::default());
    let memory = Arc::new(RecordingPass::default());
    let redis_owned = Arc::clone(&redis);
    let redis_port: Arc<dyn SpendFlushPassPort> = redis_owned;
    let memory_owned = Arc::clone(&memory);
    let memory_port: Arc<dyn SpendFlushPassPort> = memory_owned;
    let shutdown =
        ProductionShutdown::new(redis_port, memory_port, Arc::new(RecordingLogs::default()));
    shutdown.flush_spend_counters(None).await.unwrap();
    assert!(redis.calls().is_empty());
    assert!(memory.calls().is_empty());
    let memory_runtime = spend_runtime(false, None);
    shutdown
        .flush_spend_counters(Some(&memory_runtime))
        .await
        .unwrap();
    assert_eq!(memory.calls(), vec![SPEND_JOB_RETRIES]);
    assert!(redis.calls().is_empty());
    let redis_runtime = spend_runtime(true, Some(false));
    shutdown
        .flush_spend_counters(Some(&redis_runtime))
        .await
        .unwrap();
    assert_eq!(redis.calls(), vec![SPEND_JOB_RETRIES]);
    assert_eq!(memory.calls(), vec![SPEND_JOB_RETRIES]);
}

#[tokio::test]
async fn flush_spend_counters_reports_a_failing_pass() {
    let failing = Arc::new(RecordingPass::failing());
    let shutdown = ProductionShutdown::new(
        Arc::new(RecordingPass::default()),
        failing,
        Arc::new(RecordingLogs::default()),
    );
    let runtime = spend_runtime(false, None);
    let error = shutdown
        .flush_spend_counters(Some(&runtime))
        .await
        .expect_err("a failing memory pass fails the step");
    assert_eq!(error.step, "flush_spend_counters");
    assert!(chain_contains(&error, "the in-memory spend flush failed"));
    assert!(chain_contains(&error, "spend flush failed"));
}

fn admitted_work() -> SpendAccounting {
    SpendAccounting {
        response_cost: Some(SpendAmount(Decimal::new(25, 2))),
        user_id: Some("alice".to_owned()),
        hashed_token: Some("hash-1".to_owned()),
        team_id: None,
        org_id: None,
        project_id: None,
        end_user_id: None,
        model_access_groups: Vec::new(),
        payload: SpendLogRow::new(),
    }
}

fn assert_flushed_counters(runtime: &SpendRuntime, pass: &RecordingPass) {
    assert!(runtime.shutdown_signal.is_cancelled());
    assert!(runtime.tasks.is_closed());
    assert!(runtime.sender.lock().unwrap().is_none());
    let seen = pass.seen();
    assert_eq!(seen.len(), 1);
    let amount = SpendAmount(Decimal::new(25, 2));
    assert_eq!(seen[0].user_list_transactions.get("alice"), Some(&amount));
    assert_eq!(seen[0].key_list_transactions.get("hash-1"), Some(&amount));
}

#[tokio::test]
async fn flush_spend_counters_waits_for_admitted_accounting_before_commit() {
    let runtime = spend_runtime(false, None);
    let pass = Arc::new(RecordingPass::inspecting(Arc::clone(&runtime)));
    let pass_owned = Arc::clone(&pass);
    let pass_port: Arc<dyn SpendFlushPassPort> = pass_owned;
    let logs = Arc::new(RecordingLogs::with_queued(1));
    let logs_owned = Arc::clone(&logs);
    let logs_port: Arc<dyn SpendLogsPort> = logs_owned;
    let shutdown =
        ProductionShutdown::new(Arc::new(RecordingPass::default()), pass_port, logs_port);
    runtime.admit(admitted_work()).await.unwrap();
    timeout(
        Duration::from_secs(5),
        shutdown.flush_spend_counters(Some(&runtime)),
    )
    .await
    .expect("the flush finishes after draining accounting")
    .unwrap();
    assert_flushed_counters(&runtime, &pass);
    shutdown.drain_spend_logs(Some(&runtime)).await.unwrap();
    assert_eq!(logs.run_calls(), 1);
}

#[tokio::test]
async fn gateway_flush_timeout_keeps_the_elapsed_source() {
    let elapsed = timeout(Duration::ZERO, pending::<()>()).await.unwrap_err();
    let error = GatewayFlushFailure::Timeout(Duration::from_secs(1), elapsed);
    assert_eq!(
        error.to_string(),
        "the gateway request upsert timed out after 1s"
    );
    let source = error.source().expect("the elapsed error is the source");
    assert!(source.downcast_ref::<Elapsed>().is_some());
}

#[tokio::test]
async fn drain_spend_logs_drains_queued_rows_and_reports_failures() {
    let logs = Arc::new(RecordingLogs::with_queued(2));
    let logs_owned = Arc::clone(&logs);
    let logs_port: Arc<dyn SpendLogsPort> = logs_owned;
    let shutdown = ProductionShutdown::new(
        Arc::new(RecordingPass::default()),
        Arc::new(RecordingPass::default()),
        logs_port,
    );
    shutdown.drain_spend_logs(None).await.unwrap();
    assert_eq!(logs.run_calls(), 0);
    let runtime = spend_runtime(false, None);
    shutdown.drain_spend_logs(Some(&runtime)).await.unwrap();
    assert_eq!(logs.run_calls(), 1);
    let failing_logs = Arc::new(RecordingLogs::failing());
    let failing_shutdown = ProductionShutdown::new(
        Arc::new(RecordingPass::default()),
        Arc::new(RecordingPass::default()),
        failing_logs,
    );
    let failing_runtime = spend_runtime(false, None);
    let error = failing_shutdown
        .drain_spend_logs(Some(&failing_runtime))
        .await
        .expect_err("a failing log drain fails the step");
    assert_eq!(error.step, "drain_spend_logs");
    assert!(error.to_string().contains("spend logs failed"));
}

#[tokio::test]
async fn disconnect_response_cache_cancels_the_tracker() {
    let shutdown = test_shutdown();
    let tracker = cache_tracker();
    let runtime = cache_runtime();
    shutdown
        .disconnect_response_cache(&tracker, &runtime)
        .await
        .unwrap();
    assert!(tracker.cancellation.is_cancelled());
    assert!(runtime.slot.get().is_none());
}

async fn shutdown_without_scheduled_or_spend_resources(shutdown: &ProductionShutdown) {
    shutdown.pause_scheduled_jobs(None).await.unwrap();
    let state = shutdown_state();
    shutdown.start_shutdown(&state).await.unwrap();
    shutdown.wait_for_drain(&state).await.unwrap();
    shutdown.stop_view_setup().await.unwrap();
    shutdown.drain_spend_producer(None).await.unwrap();
    let bad_env = environment_map(&[("SCHEDULED_JOB_SHUTDOWN_FINISH_TIMEOUT_SECONDS", "bad")]);
    shutdown.stop_in_flight_jobs(None, &bad_env).await.unwrap();
    shutdown.flush_spend_counters(None).await.unwrap();
    shutdown.drain_spend_logs(None).await.unwrap();
    shutdown.stop_config_sync(None).await.unwrap();
    shutdown.stop_auth_invalidation(None).await.unwrap();
}

async fn shutdown_without_running_resources(shutdown: &ProductionShutdown, running: &mut Running) {
    shutdown.stop_token_refresh(running).await.unwrap();
    shutdown.stop_token_refresh(running).await.unwrap();
    shutdown.deregister_heartbeat(running).await.unwrap();
    shutdown.deregister_heartbeat(running).await.unwrap();
    shutdown.disconnect_database(running).await.unwrap();
    shutdown.disconnect_database(running).await.unwrap();
    shutdown.drain_post_call_redis_batches().await.unwrap();
    let tracker = cache_tracker();
    let runtime = cache_runtime();
    shutdown
        .disconnect_response_cache(&tracker, &runtime)
        .await
        .unwrap();
    let handler = JwtHandler::default();
    shutdown.close_jwt_handler(&handler).await.unwrap();
    shutdown.close_writer_client().await.unwrap();
    shutdown.billing_metrics_shutdown(None).await.unwrap();
    let registry = active_registry();
    shutdown
        .billing_metrics_shutdown(Some(&registry))
        .await
        .unwrap();
}

#[tokio::test]
async fn shutdown_without_resources_is_noop() {
    let shutdown = test_shutdown();
    shutdown_without_scheduled_or_spend_resources(&shutdown).await;
    let mut running = empty_running();
    shutdown_without_running_resources(&shutdown, &mut running).await;
    assert!(running.pool.is_none());
    assert!(running.heartbeat.is_none());
}

#[tokio::test]
async fn flush_langfuse_reports_the_flush_result() {
    let shutdown = test_shutdown();
    assert_eq!(shutdown.flush_langfuse().await.unwrap(), Some(true));
}

#[tokio::test]
async fn flush_gateway_requests_logs_and_restores_without_a_database() {
    let shutdown = test_shutdown();
    let handle = empty_handle();
    let acc = GatewayRequestAccumulator::default();
    shutdown
        .flush_gateway_requests(&handle, &acc)
        .await
        .unwrap();
    acc.record("completion", "/v1/chat/completions", 200);
    let (logs, guard) = capture_logs();
    shutdown
        .flush_gateway_requests(&handle, &acc)
        .await
        .unwrap();
    drop(guard);
    assert!(
        logs.contents()
            .contains("failed to commit 1 rows, retrying on the next flush:")
    );
    assert_eq!(acc.drain().len(), 1);
}

const PENDING_NOW: &str = "2024-05-06T07:08:09.123+00:00";

struct PendingRepository;

#[async_trait]
impl AuditLogRepository for PendingRepository {
    fn available(&self) -> bool {
        true
    }

    async fn insert_audit_log(&self, _record: &AuditLogRecord) -> Result<(), AuditRepositoryError> {
        pending::<()>().await;
        Ok(())
    }
}

struct NoAuditCallbacks;

impl LoggerResolver for NoAuditCallbacks {
    fn resolve(
        &self,
        _name: &str,
        _params: &BTreeMap<String, String>,
    ) -> Result<Option<Arc<dyn CallbackLogger>>, RegistryError> {
        Ok(None)
    }
}

impl DedicatedAuditLoggerBuilder for NoAuditCallbacks {
    fn build(&self, _params: &JsonValue) -> Result<Arc<dyn CallbackLogger>, AuditLoggerBuildError> {
        Err(AuditLoggerBuildError::Parameters {
            source: serde_json::from_str::<String>("[").unwrap_err(),
        })
    }
}

fn pending_record() -> AuditLogRecord {
    AuditLogRecord {
        id: "audit-1".to_owned(),
        updated_at: DateTime::parse_from_rfc3339(PENDING_NOW).expect("the timestamp parses"),
        changed_by: None,
        changed_by_api_key: None,
        action: AuditAction::Created,
        table_name: AuditTable::Key,
        object_id: "key-1".to_owned(),
        before_value: None,
        updated_values: None,
    }
}

fn pending_service(worker_settings: WorkerSettings) -> AuditService {
    let delivery = Arc::new(AuditDelivery {
        named: NamedAuditCallbacks {
            resolver: Arc::new(NoAuditCallbacks),
            dedicated: Arc::new(NoAuditCallbacks),
            cache: Mutex::default(),
        },
        worker: LoggingWorker::start(worker_settings).expect("the delivery worker starts"),
    });
    AuditService::start(AuditServiceDeps {
        settings: AuditSettings::default(),
        callbacks: Vec::new(),
        delivery,
        repository: Arc::new(PendingRepository),
        clock: Arc::new(SystemAuditClock),
        new_id: Arc::new(|| "audit-1".to_owned()),
        worker_settings,
    })
    .expect("the audit service starts")
}

#[tokio::test(start_paused = true)]
async fn join_config_workers_ends_within_the_bound() {
    let workers = Workers {
        slots: Arc::new(Semaphore::new(1)),
        live: Mutex::new(Vec::new()),
        drain: Mutex::new(None),
    };
    let (release, released) = sync_channel::<()>(1);
    let (finished, finished_rx) = sync_channel::<()>(1);
    let handle = Builder::new()
        .name("blocked-config-worker".to_owned())
        .spawn(move || {
            let _released = released.recv();
            let _sent = finished.send(());
        })
        .unwrap();
    workers.live.lock().unwrap().push(handle);
    let shutdown = test_shutdown();
    let (logs, _guard) = capture_logs();
    let started = Instant::now();
    timeout(
        Duration::from_secs(400),
        shutdown.join_config_workers(&workers),
    )
    .await
    .expect("the join step returns at its bound")
    .unwrap();
    assert!(started.elapsed() >= Duration::from_secs(300));
    assert!(
        logs.contents().contains(
            "the config overlay worker threads did not finish joining within 300 seconds"
        )
    );
    release.send(()).unwrap();
    finished_rx.recv_timeout(Duration::from_secs(10)).unwrap();
}

#[tokio::test]
async fn join_config_workers_waits_for_a_running_thread() {
    let workers = Arc::new(Workers {
        slots: Arc::new(Semaphore::new(1)),
        live: Mutex::new(Vec::new()),
        drain: Mutex::new(None),
    });
    let (release, released) = sync_channel::<()>(1);
    let (finished, finished_rx) = sync_channel::<()>(1);
    let handle = Builder::new()
        .name("running-config-worker".to_owned())
        .spawn(move || {
            let _released = released.recv();
            let _sent = finished.send(());
        })
        .unwrap();
    workers.live.lock().unwrap().push(handle);
    let shutdown = test_shutdown();
    let task_workers = Arc::clone(&workers);
    let mut tasks = JoinSet::new();
    tasks.spawn(async move { shutdown.join_config_workers(&task_workers).await });
    yield_now().await;
    assert!(tasks.try_join_next().is_none());
    release.send(()).unwrap();
    finished_rx.recv_timeout(Duration::from_secs(10)).unwrap();
    let joined = timeout(Duration::from_secs(10), tasks.join_next())
        .await
        .expect("the join step finishes once the worker is released")
        .expect("the join task is still in the set")
        .expect("the join task did not panic");
    joined.unwrap();
    assert!(workers.live.lock().unwrap().is_empty());
}

#[tokio::test]
async fn join_config_workers_maps_an_overlay_error_to_the_step() {
    let (sender, receiver) = watch::channel(false);
    drop(sender);
    let workers = Workers {
        slots: Arc::new(Semaphore::new(1)),
        live: Mutex::new(Vec::new()),
        drain: Mutex::new(Some(receiver)),
    };
    let shutdown = test_shutdown();
    let error = shutdown
        .join_config_workers(&workers)
        .await
        .expect_err("a closed drain channel fails the join step");
    assert_eq!(error.step, "join_config_workers");
    assert!(
        error
            .to_string()
            .contains("the off-runtime config worker is unavailable"),
        "{error}"
    );
}

#[tokio::test(start_paused = true)]
async fn stop_audit_ends_within_the_drain_bound() {
    let worker_settings = WorkerSettings {
        max_queue_size: 8,
        concurrency: 1,
        event_timeout: Duration::from_secs(3600),
        shutdown_drain: Duration::from_secs(1),
        timeout_summary_window: Duration::from_secs(1),
    };
    let service = pending_service(worker_settings);
    assert_eq!(
        service.try_submit(pending_record()),
        AuditSubmission::Accepted
    );
    yield_now().await;
    let shutdown = test_shutdown();
    let started = Instant::now();
    timeout(Duration::from_secs(10), shutdown.stop_audit(&service))
        .await
        .expect("the audit drain ends within its timeout")
        .unwrap();
    assert!(started.elapsed() >= Duration::from_secs(1));
}
