use std::sync::Arc;

use async_trait::async_trait;
use betterlite_logging::callback_logger::CallbackLogger;
use betterlite_logging::callback_logger::error::LoggerError;
use betterlite_logging::callback_logger::event::LoggerEvent;
use betterlite_router::cost_routing::service::{CostRouter, SuccessEvent};
use betterlite_router::cost_routing::window::WindowCounters;
use betterlite_router::router_observations::logged::model_info_id;
use betterlite_router::routing_state_store::RoutingStateStore;
use futures_util::FutureExt as _;
use tokio::runtime::Handle;
use tokio_util::task::TaskTracker;

use super::{CHAT_CALL_TYPES, COST_NAME, model_group};

// LowestCostLoggingHandler: each success counts one request and the chat reply's tokens in the group's minute
pub struct CostLogger {
    pub router: Arc<CostRouter<WindowCounters<RoutingStateStore>>>,
    // The local map updates immediately. A saturated counter can also need a remote flush.
    pub tracker: TaskTracker,
}

// the logged group and deployment, and the usage a ModelResponse carries; any other reply counts no tokens
fn logged(event: &LoggerEvent) -> SuccessEvent<'_> {
    let payload = &event.payload;
    let chat = CHAT_CALL_TYPES.contains(&payload.call_type.as_str());
    SuccessEvent {
        call_type: Some(payload.call_type.as_str()),
        model_group: model_group(event),
        deployment_id: model_info_id(&event.litellm_metadata).or(payload.model_id.as_deref()),
        total_tokens: if chat { payload.total_tokens } else { 0 },
    }
}

#[async_trait]
impl CallbackLogger for CostLogger {
    fn callback_name(&self) -> &str {
        COST_NAME
    }

    fn log_success_event(&self, event: &LoggerEvent) -> Result<(), LoggerError> {
        let router = Arc::clone(&self.router);
        let owned = event.clone();
        let mut write = Box::pin(async move { router.record_success(&logged(&owned)).await });
        if write.as_mut().now_or_never().is_some() {
            return Ok(());
        }
        match Handle::try_current() {
            Ok(runtime) => {
                self.tracker.spawn_on(write, &runtime);
            }
            Err(error) => tracing::warn!(%error, "no runtime to update the cost map"),
        }
        Ok(())
    }

    async fn async_log_success_event(&self, event: Arc<LoggerEvent>) -> Result<(), LoggerError> {
        self.router.record_success(&logged(&event)).await;
        Ok(())
    }
}
