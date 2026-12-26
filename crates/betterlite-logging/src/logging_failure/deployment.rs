use std::sync::Arc;

use async_trait::async_trait;

use crate::logging_metadata::exception::ExceptionFacts;
use crate::logging_state::LoggingState;

// the typed exception and the prepared call details, which the standard logging payload alone cannot carry
pub struct DeploymentFailureEvent<'event> {
    pub exception: &'event ExceptionFacts,
    pub state: &'event LoggingState,
}

// Router.deployment_callback_on_failure's seat: a listener logs its own errors, as LiteLLM's callback loop does
#[async_trait]
pub trait DeploymentFailureListener: Send + Sync {
    async fn deployment_failed(&self, event: &DeploymentFailureEvent<'_>);
}

// awaited in turn, so the cooldown is written before the request goes on, as LiteLLM's "DO NOT MAKE THREADED" asks
pub(crate) async fn notify_deployment_listeners(
    listeners: &[Arc<dyn DeploymentFailureListener>],
    exception: &ExceptionFacts,
    state: &LoggingState,
) {
    let event = DeploymentFailureEvent { exception, state };
    for listener in listeners {
        listener.deployment_failed(&event).await;
    }
}
