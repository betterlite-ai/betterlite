use std::sync::{Arc, PoisonError, RwLock};

use async_trait::async_trait;
use betterlite_logging::callback_logger::CallbackLogger;
use betterlite_logging::callback_logger::error::LoggerError;
use betterlite_logging::callback_logger::event::LoggerEvent;
use betterlite_logging::logging_pre_post::error::PrePostError;
use betterlite_logging::logging_pre_post::hooks::{ApiCallLogger, PostCallEvent, PreCallEvent};
use betterlite_logging::registry::CallbackRegistry;
use betterlite_logging::registry::phases::CallbackList;
use betterlite_models::decisions::Json;
use betterlite_router::least_busy::LeastBusy;
use betterlite_router::least_busy::error::LeastBusyWarning;
use betterlite_router::least_busy::identity::{AttemptFacts, deployment_ref, request_count_key};
use betterlite_router::router_observations::logged::request_facts;
use betterlite_router::routing_value_store::RouteKey;
use indexmap::IndexMap;
use tokio::runtime::Handle;
use tokio_util::task::TaskTracker;

use super::{LEAST_BUSY_NAME, model_group};

// LeastBusyLoggingHandler keeps no guard: pre-call adds one under the attempt's key, and success or failure takes it back
pub struct LeastBusyLogger {
    pub service: Arc<LeastBusy>,
    // a synchronous hook cannot await the shared add, so it rides the server's tracker
    pub tracker: TaskTracker,
}

impl LeastBusyLogger {
    // _increment: this worker's count at once, then the shared floor, and a failed write only warns
    fn increment(&self, facts: &AttemptFacts<'_>, delta: i64) {
        let Some(key) = counter_key(facts) else {
            return;
        };
        if let Some(warning) = self.service.add_local(&key, delta) {
            unwritten(&warning);
            return;
        }
        if self.service.shared.is_none() {
            return;
        }
        let service = Arc::clone(&self.service);
        let shared = async move {
            if let Some(warning) = service.add_shared(&key, delta).await {
                unwritten(&warning);
            }
        };
        match Handle::try_current() {
            Ok(runtime) => {
                self.tracker.spawn_on(shared, &runtime);
            }
            Err(error) => {
                tracing::warn!(%error, "no runtime to update the shared in-flight count");
            }
        }
    }

    // _async_increment: the same two writes, the shared one awaited in the hook
    async fn async_increment(&self, facts: &AttemptFacts<'_>, delta: i64) {
        let Some(key) = counter_key(facts) else {
            return;
        };
        let written = match self.service.add_local(&key, delta) {
            Some(warning) => Some(warning),
            None => self.service.add_shared(&key, delta).await,
        };
        if let Some(warning) = written {
            unwritten(&warning);
        }
    }
}

// _deployment_ref and _request_count_key: a batch retrieve, or a call missing its group or id, counts nothing
fn counter_key(facts: &AttemptFacts<'_>) -> Option<RouteKey> {
    let reference = deployment_ref(facts)?;
    request_count_key(&reference.model_group, &reference.deployment_id)
        .inspect_err(
            |error| tracing::warn!(%error, "least-busy routing cannot name the in-flight count"),
        )
        .ok()
}

fn unwritten(warning: &LeastBusyWarning) {
    tracing::warn!(
        ?warning,
        "least-busy routing could not update the in-flight count"
    );
}

// the logged call's group, deployment and call type, which _deployment_ref reads off kwargs
fn logged_facts(event: &LoggerEvent) -> AttemptFacts<'_> {
    AttemptFacts {
        model_group: model_group(event),
        deployment_id: event.payload.model_id.as_deref(),
        call_type: Some(event.payload.call_type.as_str()),
    }
}

impl ApiCallLogger for LeastBusyLogger {
    // log_pre_api_call reads model_call_details, whose litellm_params carry the merged deployment
    fn log_pre_api_call(&self, event: &PreCallEvent<'_>) -> Result<(), PrePostError> {
        let Json::Object(details) = event.details else {
            return Ok(());
        };
        let Some(Json::Object(params)) = details.get("litellm_params") else {
            return Ok(());
        };
        let request = request_facts(params);
        let call_type = match details.get("call_type") {
            Some(Json::Text(kind)) => Some(kind.as_str()),
            Some(
                Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_),
            )
            | None => None,
        };
        let facts = AttemptFacts {
            model_group: request.model_group,
            deployment_id: request.deployment_id,
            call_type,
        };
        self.increment(&facts, 1);
        Ok(())
    }

    fn log_post_api_call(&self, _event: &PostCallEvent<'_>) -> Result<(), PrePostError> {
        Ok(())
    }
}

#[async_trait]
impl CallbackLogger for LeastBusyLogger {
    fn callback_name(&self) -> &str {
        LEAST_BUSY_NAME
    }

    fn log_success_event(&self, event: &LoggerEvent) -> Result<(), LoggerError> {
        self.increment(&logged_facts(event), -1);
        Ok(())
    }

    fn log_failure_event(&self, event: &LoggerEvent) -> Result<(), LoggerError> {
        self.increment(&logged_facts(event), -1);
        Ok(())
    }

    async fn async_log_success_event(&self, event: Arc<LoggerEvent>) -> Result<(), LoggerError> {
        self.async_increment(&logged_facts(&event), -1).await;
        Ok(())
    }

    async fn async_log_failure_event(&self, event: Arc<LoggerEvent>) -> Result<(), LoggerError> {
        self.async_increment(&logged_facts(&event), -1).await;
        Ok(())
    }
}

// litellm.input_callback's pre-call run: a registry entry is a CallbackLogger, which has no log_pre_api_call, so the listed least-busy entry is reached through its own hook
pub struct InputHooks {
    pub registry: Arc<RwLock<CallbackRegistry>>,
    pub least_busy: Option<Arc<LeastBusyLogger>>,
}

impl InputHooks {
    // Logging.pre_call hands the input callbacks model_call_details, whose litellm_params hold the attempt's metadata and model_info
    pub fn log_pre_api_call(&self, request: &IndexMap<String, Json>) {
        let Some(logger) = &self.least_busy else {
            return;
        };
        let listed = self
            .registry
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .list_identities(CallbackList::Input)
            .iter()
            .any(|identity| identity.class_name == LEAST_BUSY_NAME);
        if !listed {
            return;
        }
        let model = match request.get("model") {
            Some(Json::Text(model)) => model.as_str(),
            Some(
                Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_),
            )
            | None => "",
        };
        let no_messages = Json::Null;
        let event = PreCallEvent {
            model,
            messages: request.get("messages").unwrap_or(&no_messages),
            details: &pre_call_details(request),
        };
        if let Err(error) = logger.log_pre_api_call(&event) {
            tracing::warn!(%error, "the least-busy pre-call hook failed");
        }
    }
}

// the model_call_details slice the hook reads: litellm_params with the metadata and model_info the router merged in
fn pre_call_details(request: &IndexMap<String, Json>) -> Json {
    let mut params = IndexMap::new();
    for key in ["metadata", "model_info"] {
        if let Some(value) = request.get(key) {
            params.insert(key.to_owned(), value.clone());
        }
    }
    Json::Object(IndexMap::from([(
        "litellm_params".to_owned(),
        Json::Object(params),
    )]))
}
