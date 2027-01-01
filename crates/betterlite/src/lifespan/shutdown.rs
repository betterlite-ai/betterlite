use std::future::Future;
use std::process;

use betterlite_logging::metrics_cleanup::mark_worker_exit;
use betterlite_server_management::python_hooks::PythonHooks;

use tokio::sync::Mutex as AsyncMutex;

use crate::background_jobs::ADD_DEPLOYMENT_JOB_ID;
use crate::job_scheduler::ProxyScheduler;
use crate::lifespan::error::{LifespanError, StepError};
use crate::lifespan::ports::ShutdownSteps;
use crate::lifespan::ports::shutdown_step::ShutdownStep;
use crate::lifespan::started::Started;

const LANGFUSE_INCOMPLETE: &str = "Langfuse shutdown flush incomplete: a channel did not finish within 10000ms or a batch was rejected (see the export errors above); remaining spans are left to the background exporter";

macro_rules! step {
    ($step:ident => $call:expr) => {
        guarded(ShutdownStep::$step, $call).await?
    };
}

pub struct ShutdownInputs<'steps> {
    pub steps: &'steps dyn ShutdownSteps,
    pub python_hooks: &'steps PythonHooks,
}

pub async fn stop(inputs: ShutdownInputs<'_>, started: Started) -> Result<(), LifespanError> {
    let mut runner = Runner { inputs, started };
    let mut first = runner.sequence().await.err();
    release_scheduler(runner.started.stop.scheduler.as_deref()).await;
    if let Some(tracing) = runner.started.stop.tracing.take() {
        match tracing.session.close().await {
            Ok(()) => {}
            Err(error) if first.is_none() => first = Some(LifespanError::Step(error)),
            Err(error) => tracing::error!(
                "closing the agent tracing session failed after another shutdown error: {error}"
            ),
        }
    }
    runner.inputs.python_hooks.shutdown().await;
    mark_worker_exit(
        process::id(),
        runner.started.stop.prometheus_directory.as_deref(),
    );
    first.map_or(Ok(()), Err)
}

// The deployment job owns the sync whose cleanup slot points back to this scheduler.
pub(super) async fn release_scheduler(scheduler: Option<&AsyncMutex<ProxyScheduler>>) {
    let Some(live) = scheduler else {
        return;
    };
    let mut jobs = live.lock().await;
    jobs.shutdown();
    if jobs.get_job(ADD_DEPLOYMENT_JOB_ID).is_some()
        && let Err(error) = jobs.remove_job(ADD_DEPLOYMENT_JOB_ID)
    {
        tracing::error!("failed to remove the deployment job: {error}");
    }
}

struct Runner<'steps> {
    inputs: ShutdownInputs<'steps>,
    started: Started,
}

async fn guarded<F>(step: ShutdownStep, future: F) -> Result<(), LifespanError>
where
    F: Future<Output = Result<(), StepError>>,
{
    match step.tolerated_message() {
        Some(message) => {
            if let Err(error) = future.await {
                tracing::error!("{message}: {error}");
            }
            Ok(())
        }
        None => future.await.map_err(LifespanError::from),
    }
}

impl Runner<'_> {
    async fn sequence(&mut self) -> Result<(), LifespanError> {
        let database = self.started.database.is_some();
        let started = self.start_steps().await;
        let audit = guarded(
            ShutdownStep::StopAudit,
            self.inputs.steps.stop_audit(&self.started.stop.audit),
        )
        .await;
        self.stop_worker_tasks().await;
        if let Err(error) = started {
            self.join_config_workers().await?;
            return Err(error);
        }
        audit?;
        if database {
            self.database_early_steps().await?;
        }
        self.finish_steps(database).await?;
        self.shutdown_event(database).await?;
        self.langfuse().await;
        Ok(())
    }

    async fn start_steps(&mut self) -> Result<(), LifespanError> {
        let steps = self.inputs.steps;
        if let Some(job) = self.started.stop.model_info.as_mut() {
            step!(RemoveModelInfoJob => steps.remove_info_job(job, self.started.stop.scheduler.as_deref()));
        }
        step!(PauseScheduledJobs => steps.pause_scheduled_jobs(self.started.stop.scheduler.as_deref()));
        step!(StartShutdown => steps.start_shutdown(&self.started.shutdown));
        step!(WaitForDrain => steps.wait_for_drain(&self.started.shutdown));
        Ok(())
    }

    async fn stop_worker_tasks(&self) {
        self.started.stop.health_cancel.cancel();
        self.started.tasks.close();
        self.started.tasks.wait().await;
    }

    async fn finish_steps(&self, database: bool) -> Result<(), LifespanError> {
        let steps = self.inputs.steps;
        step!(DrainSpendProducer => steps.drain_spend_producer(self.started.spend_producer.get()));
        if database {
            self.database_spend_steps().await?;
        }
        step!(StopConfigSync => steps.stop_config_sync(self.started.stop.deployment_sync.as_ref()));
        step!(StopAuthInvalidation => steps.stop_auth_invalidation(self.started.stop.deployment_sync.as_ref()));
        self.join_config_workers().await?;
        Ok(())
    }

    async fn join_config_workers(&self) -> Result<(), LifespanError> {
        let steps = self.inputs.steps;
        let workers = self.started.stop.config_workers.as_ref();
        step!(JoinConfigWorkers => steps.join_config_workers(workers));
        Ok(())
    }

    async fn database_early_steps(&mut self) -> Result<(), LifespanError> {
        let steps = self.inputs.steps;
        if let Some(running) = self.started.stop.running.as_mut() {
            step!(StopTokenRefresh => steps.stop_token_refresh(running));
        }
        if let Some(lifecycle) = self.started.stop.lifecycle.as_ref() {
            step!(StopHealthWatchdog => steps.stop_health_watchdog(lifecycle));
        }
        step!(StopViewSetup => steps.stop_view_setup());
        Ok(())
    }

    async fn database_spend_steps(&self) -> Result<(), LifespanError> {
        let steps = self.inputs.steps;
        let scheduler = self.started.stop.scheduler.as_deref();
        let environment = &self.started.stop.environment;
        step!(StopInFlightJobs => steps.stop_in_flight_jobs(scheduler, environment));
        let runtime = self.started.spend_runtime.get();
        step!(FlushSpendCounters => steps.flush_spend_counters(runtime));
        step!(DrainSpendLogs => steps.drain_spend_logs(runtime));
        Ok(())
    }

    async fn shutdown_database(&mut self) -> Result<(), LifespanError> {
        let steps = self.inputs.steps;
        if let Some(heartbeat) = self.started.stop.heartbeat.as_deref() {
            step!(DeregisterHeartbeat => steps.deregister_heartbeat(heartbeat));
        }
        if let Some(handle) = self.started.database.as_ref() {
            step!(FlushGatewayRequests => steps.flush_gateway_requests(handle, &self.started.gateway_requests));
        }
        tracing::debug!("Disconnecting from Prisma");
        let Some(running) = self.started.stop.running.as_mut() else {
            return Ok(());
        };
        step!(DisconnectDatabase => steps.disconnect_database(running));
        Ok(())
    }

    async fn shutdown_event(&mut self, database: bool) -> Result<(), LifespanError> {
        let steps = self.inputs.steps;
        tracing::info!("Shutting down LiteLLM Proxy Server");
        if database {
            self.shutdown_database().await?;
        }
        step!(DrainPostCallRedisBatches => steps.drain_post_call_redis_batches());
        step!(DisconnectResponseCache => steps.disconnect_response_cache(&self.started.cache_writes, &self.started.cache));
        step!(CloseJwtHandler => steps.close_jwt_handler(&self.started.stop.jwt_handler));
        step!(CloseWriterClient => steps.close_writer_client());
        step!(BillingMetricsShutdown => steps.billing_metrics_shutdown(self.started.stop.billing_registry.as_ref()));
        Ok(())
    }

    async fn langfuse(&self) {
        match self.inputs.steps.flush_langfuse().await {
            Ok(None) => {}
            Ok(Some(true)) => tracing::info!("Langfuse export channels flushed"),
            Ok(Some(false)) => tracing::warn!("{LANGFUSE_INCOMPLETE}"),
            Err(error) => {
                tracing::error!("Error flushing Langfuse export channels on shutdown: {error}");
            }
        }
    }
}
