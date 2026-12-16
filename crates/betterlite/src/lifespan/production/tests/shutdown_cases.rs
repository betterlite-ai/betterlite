use std::error::Error;
use std::sync::Arc;

use betterlite_auth::jwt_claims::handler::JwtHandler;
use betterlite_db::gateway_request_tracking::gateway_request_accumulator::GatewayRequestAccumulator;
use betterlite_db::spend_flush::redis::jobs::SPEND_JOB_RETRIES;
use betterlite_server_ops::database_startup::native::Running;

use super::doubles::{RecordingLogs, RecordingPass, test_shutdown};
use super::support::{
    active_registry, add_refresh_job, cache_runtime, cache_tracker, capture_logs, detached_startup,
    empty_handle, empty_running, environment_map, load_config, scheduler, shutdown_state,
    spend_runtime,
};
use crate::background_jobs::bodies::ports::{SpendFlushPassPort, SpendLogsPort};
use crate::background_jobs::{MODEL_INFO_REFRESH_JOB_ID, ModelInfoRefresh};
use crate::job_scheduler::SchedulerState;
use crate::lifespan::ports::{ModelInfoRefreshRequest, ShutdownSteps as _, StartupSteps as _};
use crate::lifespan::production::shutdown::ProductionShutdown;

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
    shutdown
        .remove_info_job(proxy, Some(&mut proxy_scheduler))
        .await
        .unwrap();
    if pause {
        assert!(proxy_scheduler.get_job(MODEL_INFO_REFRESH_JOB_ID).is_some());
    } else {
        assert!(proxy_scheduler.get_job(MODEL_INFO_REFRESH_JOB_ID).is_none());
        assert_eq!(proxy_scheduler.state(), SchedulerState::Running);
    }
}

async fn remove_job_from_private_schedulers(shutdown: &ProductionShutdown) {
    let startup = detached_startup();
    let config = load_config("", &[]);
    let env = environment_map(&[]);
    let settings = startup.general_settings_store(&config);
    let mut private = startup
        .model_info_refresh(ModelInfoRefreshRequest {
            config: &config,
            env: &env,
            refresh: None,
            scheduler: None,
            general_settings: settings,
        })
        .await
        .unwrap();
    shutdown.remove_info_job(&mut private, None).await.unwrap();
    let ModelInfoRefresh::Private(scheduler) = private else {
        panic!("the default refresh owns a private scheduler");
    };
    assert_eq!(scheduler.state(), SchedulerState::Stopped);
    assert!(scheduler.get_job(MODEL_INFO_REFRESH_JOB_ID).is_none());
    let stopped_settings = startup.general_settings_store(&config);
    let stopped = startup
        .model_info_refresh(ModelInfoRefreshRequest {
            config: &config,
            env: &env,
            refresh: None,
            scheduler: None,
            general_settings: stopped_settings,
        })
        .await
        .unwrap();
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
    let mut stopped = scheduler();
    shutdown
        .pause_scheduled_jobs(Some(&mut stopped))
        .await
        .unwrap();
    assert_eq!(stopped.state(), SchedulerState::Stopped);
    let mut running = scheduler();
    running.start();
    shutdown
        .pause_scheduled_jobs(Some(&mut running))
        .await
        .unwrap();
    assert_eq!(running.state(), SchedulerState::Paused);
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
    let mut running = scheduler();
    running.start();
    let error = shutdown
        .stop_in_flight_jobs(Some(&mut running), &invalid)
        .await
        .expect_err("invalid timeouts are rejected");
    assert_eq!(error.step, "stop_in_flight_jobs");
    assert_eq!(running.state(), SchedulerState::Running);
    let zeros = environment_map(&[
        ("SCHEDULED_JOB_SHUTDOWN_FINISH_TIMEOUT_SECONDS", "0"),
        ("SCHEDULED_JOB_SHUTDOWN_CANCEL_TIMEOUT_SECONDS", "0"),
    ]);
    shutdown
        .stop_in_flight_jobs(Some(&mut running), &zeros)
        .await
        .unwrap();
    assert_eq!(running.state(), SchedulerState::Stopped);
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
    shutdown
        .disconnect_response_cache(&tracker, None)
        .await
        .unwrap();
    assert!(tracker.cancellation.is_cancelled());
    let runtime = cache_runtime();
    let second = cache_tracker();
    shutdown
        .disconnect_response_cache(&second, Some(&runtime))
        .await
        .unwrap();
    assert!(second.cancellation.is_cancelled());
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
    shutdown
        .disconnect_response_cache(&tracker, None)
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
