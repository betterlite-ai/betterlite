use async_trait::async_trait;

use super::{CollectorLifecycle, LifecycleError};
use crate::lifespan::LifespanInputs;
use crate::lifespan::shutdown::{self, ShutdownInputs};
use crate::lifespan::startup::{self, Started};

mod tests;

pub struct LifespanCollector {
    pub inputs: LifespanInputs,
    pub started: Option<Started>,
}

#[async_trait]
impl CollectorLifecycle for LifespanCollector {
    async fn startup(&mut self) -> Result<(), LifecycleError> {
        let started =
            startup::run(&mut self.inputs)
                .await
                .map_err(|source| LifecycleError::Startup {
                    source: Box::new(source),
                })?;
        self.started = Some(started);
        Ok(())
    }

    async fn shutdown(&mut self) -> Result<(), LifecycleError> {
        let Some(started) = self.started.take() else {
            return Ok(());
        };
        let inputs = ShutdownInputs {
            steps: self.inputs.shutdown.as_ref(),
            python_hooks: self.inputs.python_hooks.as_ref(),
        };
        shutdown::run(inputs, started)
            .await
            .map_err(|source| LifecycleError::Shutdown {
                source: Box::new(source),
            })
    }
}
