mod tests;
use super::bridge::Responses;
use super::convert::Call;
use super::logging::{self, Local};
use super::session::{Host, Resources, Session};
use super::stream::answer;
use super::{invalid, provider};
use betterlite_anthropic::stream_state::state::UuidV4;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::interactions::create::acreate;
use betterlite_core::api::interactions::create::request::{
    AsyncInteractionCreateDeps, InteractionEndpoint, PollingDeps,
};
use betterlite_core::api::interactions::get::{InteractionGetDeps, InteractionGetRequest, aget};
use betterlite_core::api::interactions::lifecycle::request::BackgroundSettlement;
use betterlite_core::api::interactions::lifecycle::{InteractionLifecycleDeps, acancel, adelete};
use betterlite_core::api::interactions::streaming::call_logging::StreamHandles;
use betterlite_core::api::interactions::utils::selection::InteractionConfigs;
use betterlite_http::interactions::base::{Logging, clients::HttpClients};
use betterlite_interactions::polling::host::FetchInteraction;
use betterlite_interactions::types::response::InteractionsApiResponse;
use betterlite_logging::logging_interactions::completion::InteractionLoggingState;
use betterlite_models::decisions::Json;
use betterlite_vertex::studio_interactions::config::{
    GoogleInteractionsConfig, interaction_configs,
};
use indexmap::IndexMap;
use jiff::tz::TimeZone;
use pyo3::prelude::*;
use secrecy::ExposeSecret as _;
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

pub(super) enum Action {
    Get,
    Delete,
    Cancel,
}
impl Resources {
    fn clients(&self) -> HttpClients {
        HttpClients::new(
            self.transport.tls.clone(),
            Arc::clone(&self.transport.proxy),
        )
    }
    fn configs(
        &self,
        state: Option<InteractionLoggingState>,
    ) -> (StreamHandles, InteractionConfigs<GoogleInteractionsConfig>) {
        let handles = StreamHandles {
            state: Arc::new(Mutex::new(state)),
            callbacks: Arc::clone(&self.callbacks),
            tasks: self.tasks.clone(),
        };
        let configs = interaction_configs(&self.shared, &handles);
        (handles, configs)
    }
    async fn get(&self, request: &InteractionGetRequest<'_>) -> PyResult<InteractionsApiResponse> {
        let (_handles, configs) = self.configs(None);
        let mut state =
            logging::state(None, "aget_interaction", &self.redactor).map_err(invalid)?;
        let deps = InteractionGetDeps {
            clients: &mut self.clients(),
            logging: &mut state.logging,
            http: &mut Logging::default(),
            redactor: &self.redactor,
        };
        Box::pin(aget(&configs, deps, request))
            .await
            .map_err(|failure| provider(&failure.class))
    }
    fn fetch(self: &Arc<Self>) -> FetchInteraction<Host, PyErr> {
        let shared = Arc::clone(self);
        Arc::new(move |context| {
            let resources = Arc::clone(&shared);
            let mut kwargs = IndexMap::new();
            if let Some(key) = context.api_key {
                kwargs.insert(
                    "api_key".to_owned(),
                    Json::Text(key.expose_secret().to_owned()),
                );
            }
            if let Some(base) = context.api_base {
                kwargs.insert("api_base".to_owned(), Json::Text(base));
            }
            Box::pin(async move {
                let request = InteractionGetRequest {
                    interaction_id: &context.interaction_id,
                    custom_llm_provider: Some(&context.custom_llm_provider),
                    extra_headers: BTreeMap::new(),
                    timeout: None,
                    kwargs: &kwargs,
                };
                resources.get(&request).await
            })
        })
    }
}
impl Session {
    #[cfg_attr(test, mutants::skip)]
    pub(super) async fn create(&self, call: Call) -> PyResult<Py<PyAny>> {
        let resources = &self.resources;
        let state = logging::state(Some(&call), "acreate_interaction", &resources.redactor)
            .map_err(invalid)?;
        let (handles, configs) = resources.configs(Some(state));
        let endpoint = InteractionEndpoint {
            api_key: call.api_key.clone(),
            api_base: call.api_base.clone(),
        };
        let request = call.create(resources.timeout).map_err(invalid)?;
        let mut polls = self.polls.lock().await;
        let snapshot = resources.shared.tables.model_cost.load();
        let deps = AsyncInteractionCreateDeps {
            clients: &mut resources.clients(),
            http: &mut Logging::default(),
            logging: &handles.state,
            callbacks: &handles.callbacks,
            release: Local,
            redactor: &resources.redactor,
            resolution: &resources.shared.tables.context(&snapshot),
            endpoint: &endpoint,
            now: &SystemTime::now,
            ids: &UuidV4,
            zone: &TimeZone::UTC,
            limits: ApiLimits::default(),
            polling: PollingDeps {
                registry: &mut polls,
                fetch: resources.fetch(),
                settings: resources.polling,
            },
        };
        let operation = Responses(handles.tasks.clone());
        let result = Box::pin(acreate(deps, &configs, &operation, (), &request))
            .await
            .map_err(|failure| provider(&failure.class))?;
        drop(polls);
        let redactor = Arc::clone(&resources.redactor);
        answer(result, handles.tasks, redactor, call.api_key)
    }
    #[cfg_attr(test, mutants::skip)]
    pub(super) async fn item(&self, call: Call, action: Action) -> PyResult<String> {
        let resources = &self.resources;
        let kind = match action {
            Action::Get => {
                let request = call.get().map_err(invalid)?;
                return serde_json::to_string(&resources.get(&request).await?).map_err(invalid);
            }
            Action::Delete => "adelete_interaction",
            Action::Cancel => "acancel_interaction",
        };
        let mut state = logging::state(None, kind, &resources.redactor).map_err(invalid)?;
        let (_handles, configs) = resources.configs(None);
        let deps = InteractionLifecycleDeps {
            clients: resources.clients(),
            logging: &mut state.logging,
            http: &mut Logging::default(),
            redactor: &resources.redactor,
        };
        let request = call.lifecycle(resources.timeout).map_err(invalid)?;

        if matches!(action, Action::Delete) {
            let polls = self.polls.lock().await;
            let settlement = BackgroundSettlement {
                registry: &polls,
                fetch: resources.fetch(),
            };
            let result = Box::pin(adelete(&configs, deps, &request, settlement))
                .await
                .map_err(|failure| provider(&failure.class))?;
            drop(polls);
            serde_json::to_string(&result).map_err(invalid)
        } else {
            let result = Box::pin(acancel(&configs, deps, &request))
                .await
                .map_err(|failure| provider(&failure.class))?;
            serde_json::to_string(&result).map_err(invalid)
        }
    }
}
