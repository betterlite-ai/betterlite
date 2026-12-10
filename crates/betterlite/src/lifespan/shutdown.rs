use std::process;

use betterlite_logging::metrics_cleanup::mark_worker_exit;
use betterlite_server_management::python_hooks::PythonHooks;

use crate::lifespan::error::LifespanError;
use crate::lifespan::ports::{ShutdownStep, ShutdownSteps};
use crate::lifespan::startup::Started;

const LANGFUSE_INCOMPLETE: &str = "Langfuse shutdown flush incomplete: a channel did not finish within 10000ms or a batch was rejected (see the export errors above); remaining spans are left to the background exporter";

pub struct ShutdownInputs<'steps> {
    pub steps: &'steps dyn ShutdownSteps,
    pub python_hooks: &'steps PythonHooks,
}

pub async fn run(inputs: ShutdownInputs<'_>, started: Started) -> Result<(), LifespanError> {
    let mut runner = Runner { inputs, started };
    let mut first = runner.sequence().await.err();
    if let Some(tracing) = runner.started.tracing.take() {
        match tracing.close().await {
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
        runner.started.prometheus_directory.as_deref(),
    );
    first.map_or(Ok(()), Err)
}

struct Runner<'steps> {
    inputs: ShutdownInputs<'steps>,
    started: Started,
}

impl Runner<'_> {
    async fn sequence(&self) -> Result<(), LifespanError> {
        let database = self.started.database;
        if self.started.model_info {
            self.step(ShutdownStep::RemoveModelInfoJob).await?;
        }
        self.step(ShutdownStep::PauseScheduledJobs).await?;
        self.step(ShutdownStep::StartShutdown).await?;
        self.step(ShutdownStep::WaitForDrain).await?;
        self.database_before_spend(database).await?;
        self.step(ShutdownStep::DrainSpendProducer).await?;
        self.database_after_spend(database).await?;
        self.step(ShutdownStep::StopConfigSync).await?;
        self.step(ShutdownStep::StopAuthInvalidation).await?;
        self.shutdown_event(database).await?;
        self.langfuse().await;
        Ok(())
    }

    // the database-only steps between WaitForDrain and DrainSpendProducer
    async fn database_before_spend(&self, database: bool) -> Result<(), LifespanError> {
        if database {
            self.step(ShutdownStep::StopTokenRefresh).await?;
            self.step(ShutdownStep::StopHealthWatchdog).await?;
            self.step(ShutdownStep::StopViewSetup).await?;
        }
        Ok(())
    }

    // the database-only steps between DrainSpendProducer and StopConfigSync
    async fn database_after_spend(&self, database: bool) -> Result<(), LifespanError> {
        if database {
            self.step(ShutdownStep::StopInFlightJobs).await?;
            self.step(ShutdownStep::FlushSpendCounters).await?;
            self.step(ShutdownStep::DrainSpendLogs).await?;
        }
        Ok(())
    }

    async fn shutdown_event(&self, database: bool) -> Result<(), LifespanError> {
        tracing::info!("Shutting down LiteLLM Proxy Server");
        if database {
            self.step(ShutdownStep::DeregisterHeartbeat).await?;
            self.step(ShutdownStep::FlushGatewayRequests).await?;
            tracing::debug!("Disconnecting from Prisma");
            self.step(ShutdownStep::DisconnectDatabase).await?;
        }
        self.step(ShutdownStep::DrainPostCallRedisBatches).await?;
        self.step(ShutdownStep::DisconnectResponseCache).await?;
        self.step(ShutdownStep::CloseJwtHandler).await?;
        self.step(ShutdownStep::CloseWriterClient).await?;
        self.step(ShutdownStep::BillingMetricsShutdown).await?;
        Ok(())
    }

    // the six steps LiteLLM wraps in try/except log and let shutdown continue
    async fn step(&self, step: ShutdownStep) -> Result<(), LifespanError> {
        match step.tolerated_message() {
            Some(message) => {
                if let Err(error) = self.inputs.steps.run(step).await {
                    tracing::error!("{message}: {error}");
                }
                Ok(())
            }
            None => Ok(self.inputs.steps.run(step).await?),
        }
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
