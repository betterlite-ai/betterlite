use std::collections::BTreeMap;
use std::sync::{Arc, PoisonError};
use std::time::{Duration, TryFromFloatSecsError};

use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::settings::JsonValue;
use betterlite_config::tls::{TlsPolicy, TlsPolicyError};
use betterlite_core::api::interactions::create::AsyncFailure;
use betterlite_core::api::interactions::get::error::InteractionGetFailureError;
use betterlite_core::api::interactions::get::{InteractionGetDeps, InteractionGetRequest, aget};
use betterlite_core::api::interactions::lifecycle::error::InteractionLifecycleFailure;
use betterlite_core::api::interactions::lifecycle::request::{
    BackgroundSettlement, InteractionLifecycleRequest,
};
use betterlite_core::api::interactions::lifecycle::{InteractionLifecycleDeps, acancel, adelete};
use betterlite_core::api::interactions::streaming::call_logging::StreamHandles;
use betterlite_core::api::interactions::utils::selection::InteractionConfigs;
use betterlite_error::error::ErrorClass;
use betterlite_http::interactions::base::Logging;
use betterlite_http::interactions::base::clients::HttpClients;
use betterlite_interactions::poll_settings::{PollSettings, PollSettingsError};
use betterlite_logging::logging_interactions::completion::{BillingError, InteractionLoggingState};
use betterlite_logging::logging_interactions::reservation::ReservationRelease;
use betterlite_logging::logging_state::LoggingState;
use betterlite_logging::logging_state::correlation::CorrelationContext;
use betterlite_logging::logging_success::owned::OwnedSuccessHandler;
use betterlite_models::model_registration::JsonObject;
use betterlite_models::resolution::CatalogTables;
use betterlite_openai::openai_base_config::Object;
use betterlite_sdk::call_wrapper::error::plain_error;
use betterlite_vertex::studio_interactions::config::error::GoogleInteractionError;
use betterlite_vertex::studio_interactions::config::{
    GoogleInteractionsConfig, GoogleInteractionsShared, interaction_configs,
};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use thiserror::Error;
use tokio_util::task::TaskTracker;

use super::bridge::ResponsesBridge;
use super::create::create;
use super::polls::Polls;
use super::stream::Answer;
use crate::api::interaction_routes::processing::Operation;
use crate::app::inference::sdk_hooks::messages::status_class;
use crate::server::ServerError;
use crate::server::chat_setup::entry::RowInputs;
use crate::server::chat_setup::vertex_embedding::vertex_credential_cache;
use crate::state::{ServerState, logging_wiring};

pub(super) type Configs = InteractionConfigs<GoogleInteractionsConfig>;
pub(super) type CreateFailure = AsyncFailure<Configs, ResponsesBridge>;

#[derive(Debug, Error)]
pub enum SetupError {
    #[error("could not start interaction callbacks")]
    Logging(#[source] Box<ServerError>),
    #[error(transparent)]
    Tls(#[from] TlsPolicyError),
}

#[derive(Debug, Error)]
pub(crate) enum Failure {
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
    #[error("invalid interaction polling settings")]
    Poll(#[from] PollSettingsError),
}

impl Failure {
    // the LiteLLM exception class the failure raised; a bad argument is the caller's 400 naming the field
    pub(crate) fn class(&self) -> ErrorClass {
        let argument =
            |message: String| status_class(400, &message).unwrap_or_else(|| plain_error(&message));
        match self {
            Self::Create(error) => error.class.clone(),
            Self::Get(error) => error.class.clone(),
            Self::Cancel(error) => error.class.clone(),
            Self::Delete(error) => error.class.clone(),
            Self::Argument(error) => {
                argument(format!("invalid interaction field {}", error.path()))
            }
            Self::Timeout(_) => argument("invalid interaction field timeout".to_owned()),
            Self::Poll(error) => plain_error(&error.to_string()),
            Self::Response(_) => plain_error(&self.to_string()),
        }
    }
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

// the four SDK calls the interaction routes make, held once per process: the direct branch and the router's executors both call them
pub(crate) struct InteractionCalls<Release> {
    pub(super) state: Arc<ServerState>,
    pub(super) google: Arc<GoogleInteractionsShared>,
    pub(super) callbacks: Arc<OwnedSuccessHandler>,
    pub(super) tasks: TaskTracker,
    pub(super) tls: TlsPolicy,
    // a bad polling variable fails the create that reads it, since RouterCallsError has no place for it at startup
    pub(super) polling: Result<PollSettings, PollSettingsError>,
    pub(super) polls: Polls<Release>,
    pub(super) rows: Arc<RowInputs>,
    pub(super) release: Release,
}

impl<Release: ReservationRelease + Clone + 'static> InteractionCalls<Release> {
    pub(crate) fn new(state: &Arc<ServerState>, release: Release) -> Result<Self, SetupError> {
        let sections = &state.config.sections;
        let shared = &state.shared;
        let wiring = logging_wiring::Slot::wiring(state)
            .map_err(|error| SetupError::Logging(Box::new(error)))?;
        Ok(Self {
            state: Arc::clone(state),
            google: Arc::new(GoogleInteractionsShared {
                studio: sections.studio_identity.clone(),
                vertex: sections.vertex_credential_sources.clone(),
                mint: Arc::new(vertex_credential_cache(state)),
                tables: CatalogTables::new(Arc::clone(&shared.model_cost)),
                model_alias_map: sections
                    .bedrock_services_batch_records
                    .model_alias_map
                    .clone(),
            }),
            callbacks: Arc::clone(&wiring.success),
            tasks: shared.http.tracker.clone(),
            tls: TlsPolicy::resolve(&state.config, &shared.environment, None)?,
            polling: PollSettings::from_env_map(&shared.environment),
            polls: Polls::default(),
            rows: Arc::new(RowInputs::new(
                &state.config,
                shared.environment.clone(),
                Arc::clone(&shared.model_cost),
                Arc::clone(state.embedding_runtimes().azure),
            )),
            release,
        })
    }

    pub(super) fn clients(&self) -> HttpClients {
        HttpClients::new(
            self.tls.clone(),
            Arc::clone(&self.state.shared.client.policy),
        )
    }

    // litellm.acreate_interaction and its three siblings over one request's data and its logging state
    pub(crate) async fn call(
        &self,
        operation: Operation,
        data: Object,
        mut logging: LoggingState,
        caller: Option<Arc<UserAPIKeyAuth>>,
    ) -> Result<Answer, Failure> {
        let handles = StreamHandles {
            state: Arc::default(),
            callbacks: Arc::clone(&self.callbacks),
            tasks: self.tasks.clone(),
        };
        let configs = interaction_configs(&self.google, &handles);
        if matches!(operation, Operation::Create) {
            *handles.state.lock().unwrap_or_else(PoisonError::into_inner) =
                Some(InteractionLoggingState {
                    logging,
                    correlation: CorrelationContext::default(),
                });
            return create(self, data, handles, &configs, caller).await;
        }
        let deps = InteractionLifecycleDeps {
            clients: self.clients(),
            http: &mut Logging::default(),
            logging: &mut logging,
            redactor: &self.state.executor.redactor,
        };
        self.dispatch_item(operation, decode(data)?, deps, &configs)
            .await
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
        let request = InteractionLifecycleRequest {
            interaction_id,
            custom_llm_provider,
            extra_headers,
            timeout,
            kwargs,
            request_timeout: self.state.config.sections.routing_timeouts.global,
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
        Answer::json(&result, &result.hidden_params)
    }
}
