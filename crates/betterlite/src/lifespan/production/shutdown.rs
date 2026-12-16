use crate::job_scheduler::env::ShutdownTimeouts;
use crate::job_scheduler::shutdown::{
    pause_scheduled_jobs as pause_jobs, stop_in_flight_jobs as stop_jobs,
};
use crate::lifespan::ports::{
    Db, Env, GatewayRef, Job, ProducerRef, RegistryRef, RuntimeRef, SchedRef, ShutdownSteps,
    StepError, StepFuture, StepUnit, SyncRef,
};
use crate::lifespan::production::{LANGFUSE_FLUSH_MS, ProductionShutdown};
use crate::startup_checks::database_steps::lifecycle::DatabaseLifecycle;
use betterlite_auth::jwt_claims::handler::JwtHandler;
use betterlite_billing::lifecycle::shutdown_recorder;
use betterlite_cache::write_completion::tracker::CacheWriteTracker;
use betterlite_db::gateway_request_tracking::commit_gateway_requests::PostgresGatewayRequests;
use betterlite_db::gateway_request_tracking::flush_gateway_requests::flush_gateway_requests as flush_requests;
use betterlite_db::spend_flush::redis::jobs::SPEND_JOB_RETRIES;
use betterlite_db::spend_flush::redis::leader::dispatch::{
    SpendFlushPass, SpendUpdateTransactionHandler as Handler,
};
use betterlite_db::spend_flush::service::{ServiceFuture, SpendLogsService};
use betterlite_logging::langfuse_channels::flush_langfuse_tracing as flush_langfuse;
use betterlite_redis::request_batch::registry::drain_post_call_redis_batches as drain_redis_batches;
use betterlite_server::health_readiness::shutdown_state::ShutdownState;
use betterlite_server::shared_ports::cache::CacheRuntime;
use betterlite_server_ops::database_startup::native::Running;
use std::io;
use std::sync::Arc;
struct Unwired;
impl SpendFlushPass for Unwired {
    type Error = io::Error;
    fn commit_spend_updates(&self, _retries: u32) -> ServiceFuture<'_, Result<(), io::Error>> {
        Box::pin(async { Ok::<(), io::Error>(()) })
    }
}
impl SpendLogsService for Unwired {
    type Error = io::Error;
    fn recover_parked_logs(&self) -> ServiceFuture<'_, usize> {
        Box::pin(async { 0_usize })
    }
    fn queued_transactions(&self) -> i64 {
        0_i64
    }
    fn update_spend_logs(&self) -> ServiceFuture<'_, Result<(), io::Error>> {
        Box::pin(async { Ok::<(), io::Error>(()) })
    }
    fn run_spend_logs(&self) -> ServiceFuture<'_, Result<(), io::Error>> {
        Box::pin(async { Ok::<(), io::Error>(()) })
    }
}
impl ShutdownSteps for ProductionShutdown {
    fn remove_model_info_job<'a>(&'a self, job: Job<'a>, scheduler: SchedRef<'a>) -> StepUnit<'a> {
        Box::pin(async move {
            job.shutdown(scheduler)
                .map_err(|error| StepError::new("remove_model_info_job", error))
        })
    }
    fn pause_scheduled_jobs<'a>(&'a self, scheduler: SchedRef<'a>) -> StepUnit<'a> {
        Box::pin(async move {
            if let Some(scheduler) = scheduler {
                pause_jobs(scheduler);
            }
            Ok::<(), StepError>(())
        })
    }
    fn start_shutdown<'a>(&'a self, state: &'a ShutdownState) -> StepUnit<'a> {
        Box::pin(async move { Ok::<(), StepError>(state.start_shutdown()) })
    }
    fn wait_for_drain<'a>(&'a self, state: &'a ShutdownState) -> StepUnit<'a> {
        Box::pin(async move { Ok(state.wait_for_drain(None, false).await).map(|_| ()) })
    }
    fn stop_token_refresh<'a>(&'a self, running: &'a mut Running) -> StepUnit<'a> {
        Box::pin(async move { Ok::<(), StepError>(running.stop_refresh().await) })
    }
    fn stop_health_watchdog<'a>(&'a self, lifecycle: &'a DatabaseLifecycle) -> StepUnit<'a> {
        Box::pin(async move { Ok::<(), StepError>(lifecycle.stop().await) })
    }
    fn stop_view_setup(&self) -> StepUnit<'_> {
        Box::pin(async { Ok::<(), StepError>(()) })
    }
    fn drain_spend_producer<'a>(&'a self, producer: ProducerRef<'a>) -> StepUnit<'a> {
        Box::pin(async move {
            if let Some(producer) = producer {
                producer.drain().await;
            }
            Ok::<(), StepError>(())
        })
    }
    fn stop_in_flight_jobs<'a>(&'a self, scheduler: SchedRef<'a>, env: &'a Env) -> StepUnit<'a> {
        Box::pin(async move {
            let Some(scheduler) = scheduler else {
                return Ok::<(), StepError>(());
            };
            let timeouts = ShutdownTimeouts::from_env(env)
                .map_err(|error| StepError::new("stop_in_flight_jobs", error))?;
            stop_jobs(scheduler, timeouts.finish, timeouts.cancel).await;
            Ok::<(), StepError>(())
        })
    }
    fn flush_spend_counters<'a>(&'a self, runtime: RuntimeRef<'a>) -> StepUnit<'a> {
        Box::pin(async move {
            let Some(rt) = runtime else {
                return Ok::<(), StepError>(());
            };
            Handler::select(rt.settings.use_redis_transaction_buffer, &Unwired, &Unwired)
                .commit_spend_updates(SPEND_JOB_RETRIES)
                .await
                .map_err(|error| StepError::new("flush_spend_counters", error))
        })
    }
    fn drain_spend_logs<'a>(&'a self, runtime: RuntimeRef<'a>) -> StepUnit<'a> {
        Box::pin(async move {
            let Some(rt) = runtime else {
                return Ok::<(), StepError>(());
            };
            rt.shutdown(&Unwired)
                .await
                .map_err(|error| StepError::new("drain_spend_logs", error))
        })
    }
    fn stop_config_sync<'a>(&'a self, sync: SyncRef<'a>) -> StepUnit<'a> {
        Box::pin(async move {
            if let Some(sync) = sync {
                sync.stop_config_sync().await;
            }
            Ok::<(), StepError>(())
        })
    }
    fn stop_auth_invalidation<'a>(&'a self, sync: SyncRef<'a>) -> StepUnit<'a> {
        Box::pin(async move {
            if let Some(sync) = sync {
                sync.stop_auth_invalidation().await;
            }
            Ok::<(), StepError>(())
        })
    }
    fn deregister_heartbeat<'a>(&'a self, running: &'a mut Running) -> StepUnit<'a> {
        Box::pin(async move { Ok::<(), StepError>(running.stop_heartbeat().await) })
    }
    fn flush_gateway_requests<'a>(&'a self, db: Db<'a>, acc: GatewayRef<'a>) -> StepUnit<'a> {
        Box::pin(async move {
            let client = db
                .store
                .session()
                .await
                .map_err(|error| StepError::new("flush_gateway_requests", error))?;
            flush_requests(&PostgresGatewayRequests { client }, acc, None).await;
            Ok::<(), StepError>(())
        })
    }
    fn disconnect_database<'a>(&'a self, running: &'a mut Running) -> StepUnit<'a> {
        Box::pin(async move { Ok::<(), StepError>(running.close().await) })
    }
    fn drain_post_call_redis_batches(&self) -> StepUnit<'_> {
        Box::pin(async move { Ok::<(), StepError>(drain_redis_batches().await) })
    }
    fn disconnect_response_cache<'a>(
        &'a self,
        tracker: &'a CacheWriteTracker,
        runtime: Option<&'a Arc<CacheRuntime>>,
    ) -> StepUnit<'a> {
        Box::pin(async move {
            tracker.cancellation.cancel();
            tracker.wait_idle().await;
            if let Some(runtime) = runtime
                && let Some(cache) = runtime.slot.get()
                && let Err(error) = cache.disconnect().await
            {
                return Err(StepError::new("disconnect_response_cache", error));
            }
            Ok::<(), StepError>(())
        })
    }
    fn close_jwt_handler(&self, _handler: &JwtHandler) -> StepUnit<'_> {
        Box::pin(async { Ok::<(), StepError>(()) })
    }
    fn close_writer_client(&self) -> StepUnit<'_> {
        Box::pin(async { Ok::<(), StepError>(()) })
    }
    fn billing_metrics_shutdown<'a>(&'a self, registry: RegistryRef<'a>) -> StepUnit<'a> {
        Box::pin(async move {
            if let Some(registry) = registry {
                shutdown_recorder(registry);
            }
            Ok::<(), StepError>(())
        })
    }
    fn flush_langfuse(&self) -> StepFuture<'_, Option<bool>> {
        Box::pin(async move { Ok::<_, StepError>(Some(flush_langfuse(LANGFUSE_FLUSH_MS).await)) })
    }
}
