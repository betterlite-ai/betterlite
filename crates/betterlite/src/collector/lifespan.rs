use async_trait::async_trait;

use super::{CollectorLifecycle, LifecycleError};
use crate::lifespan::LifespanInputs;
use crate::lifespan::started::Started;
use crate::lifespan::{self, startup};

mod tests;

pub struct LifespanCollector {
    pub inputs: LifespanInputs,
    pub started: Option<Started>,
}

#[async_trait]
impl CollectorLifecycle for LifespanCollector {
    async fn startup(&mut self) -> Result<(), LifecycleError> {
        let started = lifespan::start(&mut self.inputs).await;
        self.started = Some(started.map(|result| result.started).map_err(|source| {
            LifecycleError::Startup {
                source: Box::new(source),
            }
        })?);
        Ok(())
    }

    async fn shutdown(&mut self) -> Result<(), LifecycleError> {
        let Some(started) = self.started.take() else {
            return Ok(());
        };
        lifespan::stop(
            self.inputs.shutdown.as_ref(),
            self.inputs.python_hooks.as_ref(),
            started,
        )
        .await
        .map_err(|source| LifecycleError::Shutdown {
            source: Box::new(source),
        })
    }
}
