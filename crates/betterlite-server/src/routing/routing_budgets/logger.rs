use std::sync::Arc;

use async_trait::async_trait;
use betterlite_logging::callback_logger::CallbackLogger;
use betterlite_logging::callback_logger::error::LoggerError;
use betterlite_logging::callback_logger::event::LoggerEvent;
use betterlite_logging::registry::CallbackRegistry;
use betterlite_logging::registry::identity::CallbackIdentity;
use betterlite_logging::registry::phases::CallbackList;
use betterlite_logging::registry::sink::CallbackSink;
use betterlite_models::decisions::Json;
use betterlite_router::routing_budget_state::event::{CallType, SuccessEvent};
use indexmap::IndexMap;

use super::Runtime;
use crate::state::ServerState;

// LiteLLM's class name, which keys the registry entry and /callbacks/list shows
pub const CALLBACK_NAME: &str = "RouterBudgetLimiting";

// RouterBudgetLimiting's logging half; the class overrides no failure hook, so failures keep the trait's no-op
pub struct BudgetLogger {
    pub runtime: Arc<Runtime>,
}

#[async_trait]
impl CallbackLogger for BudgetLogger {
    fn callback_name(&self) -> &str {
        CALLBACK_NAME
    }

    async fn async_log_success_event(&self, event: Arc<LoggerEvent>) -> Result<(), LoggerError> {
        let payload = &event.payload;
        // the payload's request_tags hold the same metadata tags _get_tags_from_request_kwargs reads
        let tags: Vec<String> = payload
            .request_tags
            .iter()
            .filter_map(|tag| match tag {
                Json::Text(text) => Some(text.clone()),
                Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_) => {
                    None
                }
            })
            .collect();
        let success = SuccessEvent {
            call_type: CallType::parse(Some(payload.call_type.as_str())),
            response_cost: payload.response_cost,
            model_id: payload.model_id.as_deref(),
            custom_llm_provider: payload.custom_llm_provider.as_deref(),
            tags: &tags,
        };
        self.runtime
            .log_success(&success)
            .await
            .map_err(|error| LoggerError::Delivery {
                callback: CALLBACK_NAME.to_owned(),
                message: error.to_string(),
            })
    }
}

// RouterBudgetLimiting.__init__ adds itself to litellm.callbacks, at startup after load_config's callbacks and again when a later list or the first budgeted deployment builds it
pub(crate) fn register_budget_logger(state: &ServerState, registry: &mut CallbackRegistry) {
    let Some(installed) = state.routing_budgets.current.load_full() else {
        return;
    };
    let identity = CallbackIdentity {
        class_name: CALLBACK_NAME.to_owned(),
        attributes: IndexMap::new(),
    };
    let logger = BudgetLogger {
        runtime: Arc::clone(&installed.runtime),
    };
    let sink = CallbackSink::Logger(Arc::new(logger));
    let registration = registry.register(identity, sink, CallbackList::Callbacks);
    tracing::debug!(?registration, "router budget limiter registration");
}
