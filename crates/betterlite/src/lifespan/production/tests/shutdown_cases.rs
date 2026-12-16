use betterlite_auth::jwt_claims::handler::JwtHandler;
use betterlite_db::gateway_request_tracking::gateway_request_accumulator::GatewayRequestAccumulator;

use super::support::{
    active_registry, add_refresh_job, cache_runtime, cache_tracker, capture_logs, detached_startup,
    empty_handle, empty_running, environment_map, load_config, scheduler, shutdown_state,
    spend_runtime,
};
use crate::background_jobs::{MODEL_INFO_REFRESH_JOB_ID, ModelInfoRefresh};
use crate::job_scheduler::SchedulerState;
use crate::lifespan::ports::{ShutdownSteps as _, StartupSteps as _};
use crate::lifespan::production::ProductionShutdown;
use betterlite_server_ops::database_startup::native::Running;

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
        .remove_model_info_job(proxy, Some(&mut proxy_scheduler))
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
    let mut private = startup.model_info_refresh(&config, &env).await.unwrap();
    shutdown
        .remove_model_info_job(&mut private, None)
        .await
        .unwrap();
    let ModelInfoRefresh::Private(scheduler) = private else {
        panic!("the default refresh owns a private scheduler");
    };
    assert_eq!(scheduler.state(), SchedulerState::Stopped);
    assert!(scheduler.get_job(MODEL_INFO_REFRESH_JOB_ID).is_none());
    let stopped = startup.model_info_refresh(&config, &env).await.unwrap();
    let ModelInfoRefresh::Private(mut stopped_scheduler) = stopped else {
        panic!("the default refresh owns a private scheduler");
    };
    stopped_scheduler.shutdown();
    let mut stopped_refresh = ModelInfoRefresh::Private(stopped_scheduler);
    shutdown
        .remove_model_info_job(&mut stopped_refresh, None)
        .await
        .unwrap();
    let ModelInfoRefresh::Private(final_scheduler) = stopped_refresh else {
        panic!("the refresh still owns its stopped scheduler");
    };
    assert_eq!(final_scheduler.state(), SchedulerState::Stopped);
}

#[tokio::test]
async fn remove_model_info_job_handles_each_refresh_kind() {
    let shutdown = ProductionShutdown;
    let mut disabled = ModelInfoRefresh::Disabled;
    shutdown
        .remove_model_info_job(&mut disabled, None)
        .await
        .unwrap();
    let mut proxy = ModelInfoRefresh::Proxy;
    shutdown
        .remove_model_info_job(&mut proxy, None)
        .await
        .unwrap();
    remove_job_from_scheduler(&shutdown, &mut proxy, false).await;
    remove_job_from_scheduler(&shutdown, &mut proxy, true).await;
    remove_job_from_private_schedulers(&shutdown).await;
}

#[tokio::test]
async fn pause_scheduled_jobs_pauses_only_a_running_scheduler() {
    let shutdown = ProductionShutdown;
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
    let shutdown = ProductionShutdown;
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
    let shutdown = ProductionShutdown;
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
async fn flush_spend_counters_and_drain_spend_logs_handle_optional_runtime() {
    let shutdown = ProductionShutdown;
    shutdown.flush_spend_counters(None).await.unwrap();
    shutdown.drain_spend_logs(None).await.unwrap();
    let memory = spend_runtime(false, None);
    shutdown.flush_spend_counters(Some(&memory)).await.unwrap();
    shutdown.drain_spend_logs(Some(&memory)).await.unwrap();
    let redis = spend_runtime(true, Some(false));
    shutdown.flush_spend_counters(Some(&redis)).await.unwrap();
    shutdown.drain_spend_logs(Some(&redis)).await.unwrap();
}

#[tokio::test]
async fn disconnect_response_cache_cancels_the_tracker() {
    let shutdown = ProductionShutdown;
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
    let shutdown = ProductionShutdown;
    shutdown_without_scheduled_or_spend_resources(&shutdown).await;
    let mut running = empty_running();
    shutdown_without_running_resources(&shutdown, &mut running).await;
    assert!(running.pool.is_none());
    assert!(running.heartbeat.is_none());
}

#[tokio::test]
async fn flush_langfuse_reports_the_flush_result() {
    let shutdown = ProductionShutdown;
    assert_eq!(shutdown.flush_langfuse().await.unwrap(), Some(true));
}

#[tokio::test]
async fn flush_gateway_requests_errors_without_a_database() {
    let shutdown = ProductionShutdown;
    let handle = empty_handle();
    let acc = GatewayRequestAccumulator::default();
    let error = shutdown
        .flush_gateway_requests(&handle, &acc)
        .await
        .expect_err("an empty store opens no session");
    assert_eq!(error.step, "flush_gateway_requests");
}
