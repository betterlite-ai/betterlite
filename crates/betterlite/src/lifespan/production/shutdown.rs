use std::sync::Arc;
use std::time::Duration;

use betterlite_auth::jwt_claims::handler::JwtHandler;
use betterlite_billing::lifecycle::shutdown_recorder;
use betterlite_cache::write_completion::tracker::CacheWriteTracker;
use betterlite_db::gateway_request_tracking::flush_gateway_requests::flush_gateway_requests as flush_requests;
use betterlite_logging::langfuse_channels::flush_langfuse_tracing as flush_langfuse;
use betterlite_redis::request_batch::registry::drain_post_call_redis_batches as drain_redis_batches;
use betterlite_server::health_readiness::shutdown_state::ShutdownState;
use betterlite_server::shared_ports::cache::CacheRuntime;
use betterlite_server_ops::database_startup::native::Running;
use futures_util::future::OptionFuture;
use tokio::sync::Mutex as AsyncMutex;

use super::shutdown_ports::{BoundedGatewayRequests, drain_logs, flush_spend};
use crate::background_jobs::bodies::ports::{SpendFlushPassPort, SpendLogsPort};
use crate::background_jobs::ports::WorkerHeartbeat;
use crate::job_scheduler::env::ShutdownTimeouts;
use crate::job_scheduler::shutdown::{
    pause_scheduled_jobs as pause_jobs, stop_in_flight_jobs as stop_jobs,
};
use crate::lifespan::error::StepError;
use crate::lifespan::ports::{
    Db, Env, GatewayRef, Job, ProducerRef, RegistryRef, RuntimeRef, SchedRef, ShutdownSteps,
    StepFuture, StepUnit, SyncRef,
};
use crate::lifespan::production::LANGFUSE_FLUSH_MS;
use crate::startup_checks::database_steps::lifecycle::DatabaseLifecycle;

pub(super) const GATEWAY_FLUSH_DEADLINE: Duration = Duration::from_secs(5);

enum DeploymentSyncStop {
    Config,
    AuthInvalidation,
}

async fn stop_deployment_sync(sync: SyncRef<'_>, stop: DeploymentSyncStop) {
    let Some(active) = sync else {
        return;
    };
    match stop {
        DeploymentSyncStop::Config => active.stop_config_sync().await,
        DeploymentSyncStop::AuthInvalidation => active.stop_auth_invalidation().await,
    }
}

// the ports flush_spend_counters and drain_spend_logs drive on an installed spend runtime
pub struct SpendStopPorts {
    pub redis_pass: Arc<dyn SpendFlushPassPort>,
    pub memory_pass: Arc<dyn SpendFlushPassPort>,
    pub spend_logs: Arc<dyn SpendLogsPort>,
}

pub struct ProductionShutdown {
    spend: Option<SpendStopPorts>,
    gateway_deadline: Duration,
}

// a stop without spend ports, for a start that hands its spend runtime slot to no stop port
impl Default for ProductionShutdown {
    fn default() -> Self {
        Self {
            spend: None,
            gateway_deadline: GATEWAY_FLUSH_DEADLINE,
        }
    }
}

impl ProductionShutdown {
    #[must_use]
    pub fn new(
        redis_pass: Arc<dyn SpendFlushPassPort>,
        memory_pass: Arc<dyn SpendFlushPassPort>,
        spend_logs: Arc<dyn SpendLogsPort>,
    ) -> Self {
        let ports = SpendStopPorts {
            redis_pass,
            memory_pass,
            spend_logs,
        };
        Self {
            spend: Some(ports),
            gateway_deadline: GATEWAY_FLUSH_DEADLINE,
        }
    }
    #[must_use]
    pub const fn with_gateway_deadline(mut self, deadline: Duration) -> Self {
        self.gateway_deadline = deadline;
        self
    }
}

impl ShutdownSteps for ProductionShutdown {
    fn remove_info_job<'run>(&'run self, job: Job<'run>, sched: SchedRef<'run>) -> StepUnit<'run> {
        Box::pin(async move {
            let mut held = OptionFuture::from(sched.map(AsyncMutex::lock)).await;
            job.shutdown(held.as_deref_mut())
                .map_err(|error| StepError::new("remove_model_info_job", error))
        })
    }
    fn pause_scheduled_jobs<'run>(&'run self, scheduler: SchedRef<'run>) -> StepUnit<'run> {
        Box::pin(async move {
            OptionFuture::from(scheduler.map(pause_jobs)).await;
            Ok(())
        })
    }
    fn start_shutdown<'run>(&'run self, state: &'run ShutdownState) -> StepUnit<'run> {
        Box::pin(async move {
            state.start_shutdown();
            Ok::<(), StepError>(())
        })
    }
    fn wait_for_drain<'run>(&'run self, state: &'run ShutdownState) -> StepUnit<'run> {
        Box::pin(async move { Ok(state.wait_for_drain(None, false).await).map(|_| ()) })
    }
    fn stop_token_refresh<'run>(&'run self, running: &'run mut Running) -> StepUnit<'run> {
        Box::pin(async move {
            running.stop_refresh().await;
            Ok::<(), StepError>(())
        })
    }
    fn stop_health_watchdog<'run>(
        &'run self,
        lifecycle: &'run DatabaseLifecycle,
    ) -> StepUnit<'run> {
        Box::pin(async move {
            lifecycle.stop().await;
            Ok::<(), StepError>(())
        })
    }
    fn stop_view_setup(&self) -> StepUnit<'_> {
        Box::pin(async { Ok::<(), StepError>(()) })
    }
    fn drain_spend_producer<'run>(&'run self, producer: ProducerRef<'run>) -> StepUnit<'run> {
        Box::pin(async move {
            if let Some(active) = producer {
                active.drain().await;
            }
            Ok(())
        })
    }
    fn stop_in_flight_jobs<'run>(
        &'run self,
        scheduler: SchedRef<'run>,
        env: &'run Env,
    ) -> StepUnit<'run> {
        Box::pin(async move {
            let Some(active) = scheduler else {
                return Ok::<(), StepError>(());
            };
            let timeouts = ShutdownTimeouts::from_env(env)
                .map_err(|error| StepError::new("stop_in_flight_jobs", error))?;
            stop_jobs(active, timeouts.finish, timeouts.cancel).await;
            Ok::<(), StepError>(())
        })
    }
    fn flush_spend_counters<'run>(&'run self, runtime: RuntimeRef<'run>) -> StepUnit<'run> {
        Box::pin(async move {
            flush_spend(runtime, self.spend.as_ref()).await?;
            Ok(())
        })
    }
    fn drain_spend_logs<'run>(&'run self, runtime: RuntimeRef<'run>) -> StepUnit<'run> {
        Box::pin(async move {
            drain_logs(runtime, self.spend.as_ref()).await?;
            Ok(())
        })
    }
    fn stop_config_sync<'run>(&'run self, sync: SyncRef<'run>) -> StepUnit<'run> {
        Box::pin(async move {
            stop_deployment_sync(sync, DeploymentSyncStop::Config).await;
            Ok(())
        })
    }
    fn stop_auth_invalidation<'run>(&'run self, sync: SyncRef<'run>) -> StepUnit<'run> {
        Box::pin(async move {
            stop_deployment_sync(sync, DeploymentSyncStop::AuthInvalidation).await;
            Ok(())
        })
    }
    fn deregister_heartbeat<'run>(
        &'run self,
        heartbeat: &'run dyn WorkerHeartbeat,
    ) -> StepUnit<'run> {
        Box::pin(async move {
            heartbeat.deregister().await;
            Ok::<(), StepError>(())
        })
    }
    fn flush_gateway_requests<'run>(
        &'run self,
        db: Db<'run>,
        acc: GatewayRef<'run>,
    ) -> StepUnit<'run> {
        Box::pin(async move {
            let database = BoundedGatewayRequests {
                store: Arc::clone(&db.store),
                deadline: self.gateway_deadline,
            };
            flush_requests(&database, acc, None).await;
            Ok::<(), StepError>(())
        })
    }
    fn disconnect_database<'run>(&'run self, running: &'run mut Running) -> StepUnit<'run> {
        Box::pin(async move {
            running.close().await;
            Ok::<(), StepError>(())
        })
    }
    fn drain_post_call_redis_batches(&self) -> StepUnit<'_> {
        Box::pin(async move {
            drain_redis_batches().await;
            Ok::<(), StepError>(())
        })
    }
    fn disconnect_response_cache<'run>(
        &'run self,
        tracker: &'run CacheWriteTracker,
        runtime: &'run CacheRuntime,
    ) -> StepUnit<'run> {
        Box::pin(async move {
            tracker.cancellation.cancel();
            tracker.wait_idle().await;
            if let Some(cache) = runtime.slot.get()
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
    fn billing_metrics_shutdown<'run>(&'run self, registry: RegistryRef<'run>) -> StepUnit<'run> {
        Box::pin(async move {
            if let Some(active) = registry {
                shutdown_recorder(active);
            }
            Ok(())
        })
    }
    fn flush_langfuse(&self) -> StepFuture<'_, Option<bool>> {
        Box::pin(async move { Ok::<_, StepError>(Some(flush_langfuse(LANGFUSE_FLUSH_MS).await)) })
    }
}
