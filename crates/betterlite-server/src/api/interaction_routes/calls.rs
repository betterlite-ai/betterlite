use std::collections::BTreeMap;
use std::sync::{Arc, PoisonError};
use std::time::{Duration, TryFromFloatSecsError};

use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::interactions::get::error::InteractionGetFailureError;
use betterlite_core::api::interactions::get::{InteractionGetDeps, InteractionGetRequest, aget};
use betterlite_core::api::interactions::lifecycle::error::InteractionLifecycleFailure;
use betterlite_core::api::interactions::lifecycle::request::{
    BackgroundSettlement, InteractionLifecycleRequest,
};
use betterlite_core::api::interactions::lifecycle::{InteractionLifecycleDeps, acancel, adelete};
use betterlite_core::api::interactions::streaming::call_logging::StreamHandles;
use betterlite_core::api::interactions::utils::selection::InteractionConfigs;
use betterlite_http::interactions::base::Logging;
use betterlite_http::interactions::base::clients::HttpClients;
use betterlite_logging::logging_interactions::completion::{BillingError, InteractionLoggingState};
use betterlite_logging::logging_interactions::reservation::ReservationRelease;
use betterlite_logging::logging_state::correlation::CorrelationContext;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::openai_base_config::Object;
use betterlite_vertex::studio_interactions::config::error::GoogleInteractionError;
use betterlite_vertex::studio_interactions::config::{
    GoogleInteractionsConfig, interaction_configs,
};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use thiserror::Error;

use super::create::{CreateFailure, create};
use super::reply::Answer;
use super::{Operation, Routes};
use crate::pre_call::step_port::PreCallOutput;

pub(super) type Configs = InteractionConfigs<GoogleInteractionsConfig>;

#[derive(Debug, Error)]
pub(super) enum Failure {
    #[error("the Responses bridge is unavailable")]
    Bridge,
    #[error("invalid interaction argument at {0}")]
    Argument(#[source] Box<serde_path_to_error::Error<serde_json::Error>>),
    #[error("timeout must be a non-negative number of seconds")]
    Timeout(#[from] TryFromFloatSecsError),
    #[error(transparent)]
    Create(#[from] CreateFailure),
    #[error(transparent)]
    Get(#[from] Box<InteractionGetFailureError<GoogleInteractionError>>),
    #[error(transparent)]
    Delete(#[from] Box<InteractionLifecycleFailure<GoogleInteractionError, BillingError>>),
    #[error(transparent)]
    Cancel(#[from] Box<InteractionLifecycleFailure<GoogleInteractionError>>),
    #[error("invalid interaction response")]
    Response(#[from] serde_json::Error),
}

pub(super) fn decode<T>(data: Object) -> Result<T, Failure>
where
    T: DeserializeOwned,
{
    serde_path_to_error::deserialize(JsonValue::Object(data))
        .map_err(|error| Failure::Argument(Box::new(error)))
}

#[derive(Deserialize)]
struct Item {
    interaction_id: String,
    custom_llm_provider: String,
    extra_headers: Option<BTreeMap<String, String>>,
    timeout: Option<f64>,
    #[serde(flatten)]
    kwargs: JsonObject,
}

impl<Release: ReservationRelease + Clone + 'static> Routes<Release> {
    pub(super) async fn dispatch(
        &self,
        operation: Operation,
        prepared: PreCallOutput,
        client_model: Option<&str>,
    ) -> Result<Answer, Failure> {
        let handles = StreamHandles {
            state: Arc::default(),
            callbacks: Arc::clone(&self.callbacks),
            tasks: self.tasks.clone(),
        };
        let configs = interaction_configs(&self.google, &handles);
        let PreCallOutput { data, mut logging } = prepared;
        match operation {
            Operation::Create => {
                *handles.state.lock().unwrap_or_else(PoisonError::into_inner) =
                    Some(InteractionLoggingState {
                        logging,
                        correlation: CorrelationContext::default(),
                    });
                create(self, data, handles, &configs, client_model).await
            }
            Operation::Get | Operation::Delete | Operation::Cancel => {
                let deps = InteractionLifecycleDeps {
                    clients: self.clients(),
                    http: &mut Logging::default(),
                    logging: &mut logging,
                    redactor: &self.server.executor.redactor,
                };
                self.dispatch_item(operation, decode(data)?, deps, &configs)
                    .await
            }
        }
    }

    pub(super) fn clients(&self) -> HttpClients {
        HttpClients::new(
            self.tls.clone(),
            Arc::clone(&self.server.shared.client.policy),
        )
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
            return Answer::json(&result, &result.hidden_params, None);
        }
        let request = InteractionLifecycleRequest {
            interaction_id,
            custom_llm_provider,
            extra_headers,
            timeout,
            kwargs,
            request_timeout: self.server.config.sections.routing_timeouts.global,
        };
        if matches!(operation, Operation::Delete) {
            return self.delete(configs, deps, &request).await;
        }
        let result = acancel(configs, deps, &request).await.map_err(Box::new)?;
        Answer::json(&result, &result.hidden_params, None)
    }

    async fn delete(
        &self,
        configs: &Configs,
        deps: InteractionLifecycleDeps<'_>,
        request: &InteractionLifecycleRequest<'_>,
    ) -> Result<Answer, Failure> {
        let registry = self
            .polls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(request.interaction_id)
            .cloned()
            .unwrap_or_default();
        let settlement = BackgroundSettlement {
            registry: registry.as_ref(),
            fetch: self.fetch(configs),
        };
        let result = adelete(configs, deps, request, settlement)
            .await
            .map_err(Box::new)?;
        Answer::json(&result, &result.hidden_params, None)
    }
}
