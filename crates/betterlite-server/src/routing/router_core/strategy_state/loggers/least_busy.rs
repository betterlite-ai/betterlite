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
use betterlite_router::router_core::services::RouteServices as _;
use betterlite_router::router_observations::logged::{model_info_id, request_facts};
use betterlite_router::routing_value_store::RouteKey;
use indexmap::IndexMap;
use tokio::runtime::Handle;
use tokio_util::task::TaskTracker;

use super::{LEAST_BUSY_NAME, model_group};
use crate::state::ServerState;

// LeastBusyLoggingHandler keeps no guard: pre-call adds one under the attempt's key, and success or failure takes it back
pub struct LeastBusyLogger {
    pub service: Arc<LeastBusy>,
    // a synchronous hook cannot await the shared add, so it rides the server's tracker
    pub tracker: TaskTracker,
}

impl LeastBusyLogger {
    // _increment from a synchronous hook: this worker's count at once, then the shared floor on the tracker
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

    // The async outcome hooks can await both tiers without handing work to the tracker.
    async fn release(&self, event: &LoggerEvent) {
        let Some(key) = counter_key(&logged_facts(event)) else {
            return;
        };
        if let Some(warning) = self.service.increment(&key, -1).await {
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
        deployment_id: model_info_id(&event.litellm_metadata).or(event.payload.model_id.as_deref()),
        call_type: Some(event.payload.call_type.as_str()),
    }
}

impl ApiCallLogger for LeastBusyLogger {
    fn log_pre_api_call(&self, event: &PreCallEvent<'_>) -> Result<(), PrePostError> {
        let Json::Object(details) = event.details else {
            return Ok(());
        };
        let Some(Json::Object(params)) = details.get("litellm_params") else {
            return Ok(());
        };
        let routed = request_facts(params);
        let call_type = if let Some(Json::Text(name)) = details.get("call_type") {
            Some(name.as_str())
        } else {
            None
        };
        self.increment(
            &AttemptFacts {
                model_group: routed.model_group,
                deployment_id: routed.deployment_id,
                call_type,
            },
            1,
        );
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
        self.release(&event).await;
        Ok(())
    }

    async fn async_log_failure_event(&self, event: Arc<LoggerEvent>) -> Result<(), LoggerError> {
        self.release(&event).await;
        Ok(())
    }
}

// The registry erases ApiCallLogger behind CallbackLogger, so keep its typed input hook over the same store.
pub struct InputHooks {
    pub registry: Arc<RwLock<CallbackRegistry>>,
    // the server's in-flight counts exist under every strategy, so a switch to least-busy counts from its first call
    pub least_busy: Option<Arc<LeastBusyLogger>>,
}

impl InputHooks {
    #[must_use]
    pub fn of_server(state: &ServerState) -> Self {
        let tracker = state.shared.http.tracker.clone();
        Self {
            registry: Arc::clone(&state.shared.callbacks),
            least_busy: state
                .routing
                .services()
                .least_busy()
                .map(|service| Arc::new(LeastBusyLogger { service, tracker })),
        }
    }

    // Logging.pre_call reads litellm.input_callback on every call, so the live registry decides whether least-busy counts this attempt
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
            .any(|identity| {
                identity.class_name == LEAST_BUSY_NAME && identity.attributes.is_empty()
            });
        if !listed {
            return;
        }
        // Only pass the routed identity fields to this hook. The request also carries credentials and messages.
        let mut params = IndexMap::new();
        for (bucket, key) in [("metadata", "model_group"), ("model_info", "id")] {
            if let Some(Json::Object(fields)) = request.get(bucket)
                && let Some(Json::Text(value)) = fields.get(key)
            {
                let field = IndexMap::from([(key.to_owned(), Json::Text(value.clone()))]);
                params.insert(bucket.to_owned(), Json::Object(field));
            }
        }
        let details = Json::Object(IndexMap::from([(
            "litellm_params".to_owned(),
            Json::Object(params),
        )]));
        let event = PreCallEvent {
            model: "",
            messages: &Json::Null,
            details: &details,
        };
        if let Err(error) = logger.log_pre_api_call(&event) {
            tracing::warn!(%error, "the least-busy pre-call hook failed");
        }
    }
}
