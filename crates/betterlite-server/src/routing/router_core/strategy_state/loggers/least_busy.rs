use std::sync::{Arc, PoisonError, RwLock};

use async_trait::async_trait;
use betterlite_logging::callback_logger::CallbackLogger;
use betterlite_logging::callback_logger::error::LoggerError;
use betterlite_logging::callback_logger::event::LoggerEvent;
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
    // a synchronous outcome hook cannot await the shared add, so it rides the server's tracker
    pub tracker: TaskTracker,
}

impl LeastBusyLogger {
    // _increment from a synchronous outcome hook: this worker's count at once, then the shared floor on the tracker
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

    // _async_increment: both tiers written before the hook returns, so a later release never overtakes this add
    pub async fn async_increment(&self, facts: &AttemptFacts<'_>, delta: i64) {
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
        deployment_id: model_info_id(&event.litellm_metadata).or(event.payload.model_id.as_deref()),
        call_type: Some(event.payload.call_type.as_str()),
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

// litellm.input_callback's pre-call run: a registry entry is a CallbackLogger, which has no log_pre_api_call, so the listed least-busy entry is reached through the in-flight counts it shares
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
    pub async fn log_pre_api_call(&self, request: &IndexMap<String, Json>) {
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
        // the routed request carries the metadata and model_info the router merged in, as model_call_details' litellm_params does
        let routed = request_facts(request);
        let facts = AttemptFacts {
            model_group: routed.model_group,
            deployment_id: routed.deployment_id,
            call_type: None,
        };
        logger.async_increment(&facts, 1).await;
    }
}
