use std::sync::Arc;

use async_trait::async_trait;
use betterlite_logging::callback_logger::CallbackLogger;
use betterlite_logging::callback_logger::error::LoggerError;
use betterlite_logging::callback_logger::event::{LoggerEvent, SuccessCall};
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_router::router_observations::RouterObservations;
use betterlite_router::router_observations::logged::{
    counted_tokens, deployment_usage, logged_total_tokens, request_facts,
};
use betterlite_router::router_observations::success::{
    ObservationMetadata, SuccessEvent, on_success,
};
use betterlite_router::router_observations::usage::DeploymentUsage;
use betterlite_router::routing_state::counter::RouterCounters;
use betterlite_router::routing_state_store::RoutingStateStore;
use betterlite_router_ports::proxy_router::deployment_info::deployment_model_info;
use betterlite_router_ports::proxy_router::deployment_info::deployment_model_info;
use betterlite_router_ports::proxy_router::router::ProxyRouter;
use chrono::{DateTime, Utc};

use crate::proxy_router::handle::RouterHandle;
use crate::state::ServerState;

mod tests;

// the name LiteLLM's Router gives the callable it adds to the async success list
pub const SUCCESS_CALLBACK_NAME: &str = "deployment_callback_on_success";

// Router.deployment_callback_on_success: the proxy serves async calls only, so the sync twin never counts a second success
pub struct RouterSuccesses {
    pub counters: Arc<RouterCounters<RoutingStateStore>>,
    pub router: Arc<RouterHandle>,
    pub clock: fn() -> DateTime<Utc>,
}

impl RouterSuccesses {
    // without the routing runtime there are no router callbacks, and B10374 already refuses to serve then
    #[must_use]
    pub fn of_server(state: &ServerState) -> Option<Self> {
        let runtime = state.token_limits.as_ref()?;
        Some(Self {
            counters: Arc::clone(&runtime.counters),
            router: Arc::clone(&state.shared.router),
            clock: Utc::now,
        })
    }

    fn count(&self, details: &JsonObject) {
        let Some(router) = self.router.get() else {
            return;
        };
        let Some(Json::Object(params)) = details.get("litellm_params") else {
            return;
        };
        let request = request_facts(params);
        let usage = match (request.deployment_id, request.model_group) {
            (Some(id), Some(group)) => picked_usage(&router, id, group),
            (Some(_) | None, _) => None,
        };
        let call_type = match details.get("call_type") {
            Some(Json::Text(kind)) => Some(kind.as_str()),
            Some(
                Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_),
            )
            | None => None,
        };
        let event = SuccessEvent {
            call_type,
            total_tokens: logged_total_tokens(details),
            request,
            deployment: usage.as_ref(),
        };
        let metadata = ObservationMetadata {
            counted_tokens: counted_tokens(params),
        };
        let observations = RouterObservations {
            counters: self.counters.as_ref(),
        };
        let _tpm_key = on_success(&observations, &event, &metadata, (self.clock)());
    }
}

// the picked deployment's limits come from the live catalog, and a deployment it no longer holds counts nothing
fn picked_usage(
    router: &ProxyRouter,
    deployment_id: &str,
    model_group: &str,
) -> Option<DeploymentUsage> {
    let snapshot = router.catalog_snapshot();
    let queries = router.catalog_queries(&snapshot);
    let found = match queries.lookup.get_deployment(deployment_id) {
        Ok(found) => found?,
        Err(error) => {
            tracing::debug!(%error, "deployment_callback_on_success could not read the deployment");
            return None;
        }
    };
    match deployment_model_info(router, found, model_group) {
        Ok(Some(info)) => Some(deployment_usage(found, &info)),
        // Router.__init__ registers every deployment in the cost map, so a model the map lacks reads as its own model_info
        Ok(None) => Some(deployment_usage(found, &found.model_info)),
        // _increment_deployment_usage raised after the minute success was counted, so no usage is written
        Err(error) => {
            tracing::debug!(%error, "deployment_callback_on_success could not read the router model info");
            Some(DeploymentUsage::default())
        }
    }
}

#[async_trait]
impl CallbackLogger for RouterSuccesses {
    fn callback_name(&self) -> &str {
        SUCCESS_CALLBACK_NAME
    }

    fn reads_call_details(&self) -> bool {
        true
    }

    async fn async_log_success_call(
        &self,
        _event: Arc<LoggerEvent>,
        call: Arc<SuccessCall>,
    ) -> Result<(), LoggerError> {
        self.count(&call.call_details);
        Ok(())
    }
}
