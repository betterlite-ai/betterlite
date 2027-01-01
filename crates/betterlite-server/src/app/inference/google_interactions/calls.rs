use std::sync::{Arc, PoisonError};
use std::time::Duration;

use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_core::api::interactions::get::{InteractionGetDeps, InteractionGetRequest, aget};
use betterlite_core::api::interactions::lifecycle::{
    InteractionLifecycleDeps, acancel, adelete,
    request::{BackgroundSettlement, InteractionLifecycleRequest},
};
use betterlite_core::api::interactions::streaming::call_logging::StreamHandles;
use betterlite_http::interactions::base::Logging;
use betterlite_openai::openai_base_config::Object;
use betterlite_vertex::studio_interactions::config::interaction_configs;

use super::create::create;
use super::lend::{Lend, give_back};
use crate::api::interaction_routes::{
    Operation, Resources,
    calls::{Configs, Failure, Item, decode},
    reply::Answer,
};
use crate::app::inference::failure_logging::FailureExit;
use crate::app::spend::budget::InteractionRelease;
use crate::server::chat_setup::entry::RowInputs;

pub(crate) struct InteractionCalls {
    pub(super) resources: Resources,
    pub(super) rows: Arc<RowInputs>,
    pub(super) release: InteractionRelease,
    pub(super) failure: Arc<FailureExit>,
}

impl InteractionCalls {
    pub(crate) async fn call(
        &self,
        operation: Operation,
        data: Object,
        lend: Lend<'_>,
        caller: Option<Arc<UserAPIKeyAuth>>,
    ) -> Result<Answer, Failure> {
        let handles = StreamHandles {
            state: Arc::default(),
            callbacks: Arc::clone(&self.resources.callbacks),
            tasks: self.resources.server.shared.http.tracker.clone(),
        };
        let configs = interaction_configs(&self.resources.google, &handles);
        if matches!(operation, Operation::Create) {
            return create(self, data, (handles, lend), &configs, caller).await;
        }
        let item = decode(data)?;
        let (mut logging, slot) = lend.lent();
        let deps = InteractionLifecycleDeps {
            clients: self.resources.clients(),
            http: &mut Logging::default(),
            logging: &mut logging,
            redactor: &self.resources.server.executor.redactor,
        };
        let answer = self.dispatch_item(operation, item, deps, &configs).await;
        give_back(slot, logging);
        answer
    }

    async fn dispatch_item(
        &self,
        operation: Operation,
        item: Item,
        mut deps: InteractionLifecycleDeps<'_>,
        configs: &Configs,
    ) -> Result<Answer, Failure> {
        let interaction_id = item.interaction_id.as_str();
        let custom_llm_provider = Some(item.custom_llm_provider.as_str());
        let extra_headers = item.extra_headers.unwrap_or_default();
        let timeout = item.timeout.map(Duration::try_from_secs_f64).transpose()?;
        let kwargs = &item.kwargs;
        if matches!(operation, Operation::Get) {
            let request = InteractionGetRequest {
                interaction_id,
                custom_llm_provider,
                extra_headers,
                timeout,
                kwargs,
            };
            let retrieval = InteractionGetDeps {
                clients: &mut deps.clients,
                http: deps.http,
                logging: deps.logging,
                redactor: deps.redactor,
            };
            let result = aget(configs, retrieval, &request).await.map_err(Box::new)?;
            return Answer::json(&result, &result.hidden_params);
        }
        let server = &self.resources.server;
        let request = InteractionLifecycleRequest {
            interaction_id,
            custom_llm_provider,
            extra_headers,
            timeout,
            kwargs,
            request_timeout: server.config.sections.routing_timeouts.global,
        };
        if matches!(operation, Operation::Delete) {
            return self.delete(configs, deps, &request).await;
        }
        let result = acancel(configs, deps, &request).await.map_err(Box::new)?;
        Answer::json(&result, &result.hidden_params)
    }

    async fn delete(
        &self,
        configs: &Configs,
        deps: InteractionLifecycleDeps<'_>,
        request: &InteractionLifecycleRequest<'_>,
    ) -> Result<Answer, Failure> {
        let registry = self
            .resources
            .polls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(request.interaction_id)
            .cloned()
            .unwrap_or_default();
        let settlement = BackgroundSettlement {
            registry: registry.as_ref(),
            fetch: self.resources.fetch(configs),
        };
        let result = adelete(configs, deps, request, settlement)
            .await
            .map_err(Box::new)?;
        Answer::json(&result, &result.hidden_params)
    }
}
