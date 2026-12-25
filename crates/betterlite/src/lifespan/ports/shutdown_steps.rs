use std::time::Duration;

use betterlite_auth::jwt_claims::handler::JwtHandler;
use betterlite_cache::write_completion::tracker::CacheWriteTracker;
use betterlite_server::health_readiness::shutdown_state::ShutdownState;
use betterlite_server::shared_ports::cache::CacheRuntime;
use betterlite_server_management::audit::service::AuditService;
use betterlite_server_ops::database_startup::native::Running;
use tokio::time::timeout;

use super::{
    Db, Env, GatewayRef, Job, ProducerRef, RegistryRef, RuntimeRef, SchedRef, StepFuture, StepUnit,
    SyncRef,
};
use crate::background_jobs::ports::WorkerHeartbeat;
use crate::db_config_overlay::environ::Workers;
use crate::lifespan::error::StepError;
use crate::startup_checks::database_steps::lifecycle::DatabaseLifecycle;

const CONFIG_WORKER_JOIN_TIMEOUT: Duration = Duration::from_secs(300);

pub trait ShutdownSteps: Send + Sync {
    fn remove_info_job<'run>(&'run self, job: Job<'run>, sched: SchedRef<'run>) -> StepUnit<'run>;
    fn pause_scheduled_jobs<'run>(&'run self, scheduler: SchedRef<'run>) -> StepUnit<'run>;
    fn start_shutdown<'run>(&'run self, state: &'run ShutdownState) -> StepUnit<'run>;
    fn wait_for_drain<'run>(&'run self, state: &'run ShutdownState) -> StepUnit<'run>;
    fn stop_audit<'run>(&'run self, audit: &'run AuditService) -> StepUnit<'run> {
        Box::pin(async move {
            let _report = audit.shutdown().await;
            Ok(())
        })
    }
    fn stop_token_refresh<'run>(&'run self, running: &'run mut Running) -> StepUnit<'run>;
    fn stop_health_watchdog<'run>(&'run self, lifecycle: &'run DatabaseLifecycle)
    -> StepUnit<'run>;
    fn stop_view_setup(&self) -> StepUnit<'_>;
    fn drain_spend_producer<'run>(&'run self, producer: ProducerRef<'run>) -> StepUnit<'run>;
    fn stop_in_flight_jobs<'run>(
        &'run self,
        scheduler: SchedRef<'run>,
        env: &'run Env,
    ) -> StepUnit<'run>;
    fn flush_spend_counters<'run>(&'run self, runtime: RuntimeRef<'run>) -> StepUnit<'run>;
    fn drain_spend_logs<'run>(&'run self, runtime: RuntimeRef<'run>) -> StepUnit<'run>;
    fn stop_config_sync<'run>(&'run self, sync: SyncRef<'run>) -> StepUnit<'run>;
    fn stop_auth_invalidation<'run>(&'run self, sync: SyncRef<'run>) -> StepUnit<'run>;
    fn join_config_workers<'run>(&'run self, workers: &'run Workers) -> StepUnit<'run> {
        Box::pin(async move {
            match timeout(CONFIG_WORKER_JOIN_TIMEOUT, workers.shutdown()).await {
                Ok(Ok(())) => Ok(()),
                Ok(Err(error)) => Err(StepError::new("join_config_workers", error)),
                Err(_elapsed) => {
                    tracing::warn!(
                        "the config overlay worker threads did not finish joining within 300 seconds"
                    );
                    Ok(())
                }
            }
        })
    }
    // proxy_shutdown_event deregisters the one ProxyWorkerHeartbeat the scheduler beats
    fn deregister_heartbeat<'run>(
        &'run self,
        heartbeat: &'run dyn WorkerHeartbeat,
    ) -> StepUnit<'run> {
        Box::pin(async move {
            heartbeat.deregister().await;
            Ok(())
        })
    }
    fn flush_gateway_requests<'run>(
        &'run self,
        db: Db<'run>,
        acc: GatewayRef<'run>,
    ) -> StepUnit<'run>;
    fn disconnect_database<'run>(&'run self, running: &'run mut Running) -> StepUnit<'run>;
    fn drain_post_call_redis_batches(&self) -> StepUnit<'_>;
    fn disconnect_response_cache<'run>(
        &'run self,
        tracker: &'run CacheWriteTracker,
        runtime: &'run CacheRuntime,
    ) -> StepUnit<'run>;
    fn close_jwt_handler(&self, handler: &JwtHandler) -> StepUnit<'_>;
    fn close_writer_client(&self) -> StepUnit<'_>;
    fn billing_metrics_shutdown<'run>(&'run self, registry: RegistryRef<'run>) -> StepUnit<'run>;
    fn flush_langfuse(&self) -> StepFuture<'_, Option<bool>>;
}
