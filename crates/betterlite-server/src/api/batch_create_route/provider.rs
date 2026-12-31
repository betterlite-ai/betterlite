use std::fmt::Display;
use std::sync::Arc;

use async_trait::async_trait;
use betterlite_config::sections::batch_provider_create::Settings;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::batch_create_route::error::BatchCreateRouteError;
use betterlite_core::api::batch_create_route::input::create_input;
use betterlite_core::api::batch_create_route::{DEFAULT_PROVIDER, text_of};
use betterlite_core::api::batch_provider_create::BatchProviderCreate;
use betterlite_core::api::batch_provider_create::error::BatchProviderCreateError;
use betterlite_core::api::batch_provider_create::http::BatchTransport;
use betterlite_core::api::batch_provider_read::hidden::BatchAnswer;
use betterlite_core::api::batch_route_support::provider::ProviderBatchCreate;
use betterlite_core::api::response_id_traversal::response_id::{ResponseRewriteError, transcode};
use betterlite_error::error::ErrorClass;
use betterlite_error::openai::{OpenaiExceptionInput, map_openai_exception};
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_models::resolution::{CatalogTables, ResolutionContext};
use betterlite_openai::api::batch_records::WireDecodeLimits;
use betterlite_openai::batches::records::BatchObject;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_sdk::router_batch_create::RouterBatchCreate;
use betterlite_sdk::router_call_contract::error::{FailureCause, GenericError};
use betterlite_sdk::router_call_contract::{GenericCallExecutor, GenericOutcome, GenericRequest};
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;

use secrecy::SecretString;

use super::answer::{hidden_params, split_answer};
use crate::server::chat_setup::vertex_embedding::vertex_credential_cache;
use crate::state::ServerState;
use betterlite_provider::bedrock_dispatch::runtime::user_urls;
use betterlite_provider::vertex_service_dispatch::gateway::Gateway;

const MODEL: &str = "model";
const PROVIDER: &str = "custom_llm_provider";

// litellm.acreate_batch: the direct branches and the router's acreate_batch executor share this one create
pub(super) struct ProviderCreate {
    pub(super) settings: Settings,
    pub(super) transport: Gateway,
    pub(super) tables: CatalogTables,
    pub(super) secrets: LiveSecrets,
    pub(super) limits: ApiLimits,
}

#[derive(Debug, thiserror::Error)]
pub(super) enum CreateError {
    #[error(transparent)]
    Input(Box<BatchCreateRouteError>),
    #[error(transparent)]
    Provider(Box<BatchProviderCreateError>),
}

impl CreateError {
    // the status LiteLLM's raise carries: the provider's own, a bad provider 400, anything else 500
    pub(super) fn status(&self) -> u16 {
        match self {
            Self::Input(error) => error.as_ref().status(),
            Self::Provider(error) => error.as_ref().status_code(),
        }
    }
}

impl ProviderCreate {
    pub(super) fn new(server: &ServerState) -> Self {
        let limits = ApiLimits::default();
        let sections = &server.config.sections;
        Self {
            settings: sections.batch_provider_create.clone(),
            transport: batch_transport(server, limits),
            tables: CatalogTables::new(Arc::clone(&server.shared.model_cost)),
            secrets: server.shared.live_secrets.clone(),
            limits,
        }
    }

    // acreate_batch(custom_llm_provider=provider, **data): its keywords are read by name, every other key stays behind
    pub(super) async fn create(
        &self,
        data: &JsonObject,
        provider: &str,
        resolution: &ResolutionContext<'_>,
        team_key: Option<SecretString>,
    ) -> Result<BatchObject, CreateError> {
        let mut input =
            create_input(data, provider).map_err(|error| CreateError::Input(Box::new(error)))?;
        if let Some(key) = team_key {
            input.optional_params.api_key = Some(key);
        }
        let service = BatchProviderCreate {
            settings: self.settings.clone(),
            resolution,
            transport: self.transport.clone(),
            limits: self.limits,
            secrets: self.secrets.clone(),
        };
        let created = Box::pin(service.create(&input)).await;
        Ok(created
            .map_err(|error| CreateError::Provider(Box::new(error)))?
            .batch)
    }
}

// the pooled client and decode bounds every batch provider call shares
pub(in crate::api) fn batch_transport(server: &ServerState, limits: ApiLimits) -> Gateway {
    let fallback = BatchTransport {
        client: server.shared.client.clone(),
        xai: server.config.sections.xai_identity.clone(),
        limits: WireDecodeLimits {
            max_json_bytes: limits.max_json_bytes,
            max_event_bytes: limits.max_event_bytes,
            max_items: limits.max_items,
        },
    };
    Gateway {
        fallback,
        urls: user_urls(&server.config),
        credentials: Arc::new(vertex_credential_cache(server)),
    }
}

#[async_trait]
impl ProviderBatchCall for ProviderCreate {
    type Error = CreateError;

    async fn call_provider(
        &self,
        data: &JsonObject,
        provider: &str,
    ) -> Result<BatchObject, CreateError> {
        let snapshot = self.tables.model_cost.load();
        let resolution = self.tables.context(&snapshot);
        Box::pin(self.create(data, provider, &resolution, None)).await
    }

    fn failure_status(error: &CreateError) -> u16 {
        error.status()
    }
}

// one provider call over a deployment's merged map, the call a batch route hands the router
#[async_trait]
pub(in crate::api) trait ProviderBatchCall: Send + Sync {
    type Error: Display + Send + Sync;

    async fn call_provider(
        &self,
        data: &JsonObject,
        provider: &str,
    ) -> Result<BatchObject, Self::Error>;

    fn failure_status(error: &Self::Error) -> u16;

    // set_hidden_params hangs the kwargs' provider, model and base on the batch a @client call answers
    fn answer(
        batch: &BatchObject,
        args: &JsonObject,
        provider: &str,
    ) -> Result<Json, ResponseRewriteError> {
        let model = text_of(args, MODEL);
        let answer = BatchAnswer {
            batch,
            hidden_params: hidden_params(args, provider, model.as_deref()),
        };
        transcode(&answer)
    }
}

// the call type Router runs over each deployment's merged map: acreate_batch, aretrieve_batch or acancel_batch by its provider call
pub(in crate::api) struct BatchExecutor<Provider> {
    pub(in crate::api) provider: Arc<Provider>,
}

#[async_trait]
impl<Provider> GenericCallExecutor for BatchExecutor<Provider>
where
    Provider: ProviderBatchCall + 'static,
{
    async fn call(&self, request: GenericRequest) -> Result<GenericOutcome, GenericError> {
        let args = &request.args;
        let provider = text_of(args, PROVIDER).unwrap_or_else(|| DEFAULT_PROVIDER.to_owned());
        let batch = match Box::pin(self.provider.call_provider(args, &provider)).await {
            Ok(batch) => batch,
            Err(error) => {
                let status = Provider::failure_status(&error);
                return Err(GenericError::from(provider_class(
                    &error, status, args, &provider,
                )));
            }
        };
        match Provider::answer(&batch, args, &provider) {
            Ok(json) => Ok(GenericOutcome::Json(json)),
            Err(error) => Err(GenericError::from(provider_class(
                &error, 500, args, &provider,
            ))),
        }
    }
}

// the exception the router's retry and cooldown checks read, typed from the status the provider call failed with
fn provider_class(
    error: &dyn Display,
    status: u16,
    args: &JsonObject,
    provider: &str,
) -> ErrorClass {
    let message = error.to_string();
    map_openai_exception(&OpenaiExceptionInput {
        model: text_of(args, MODEL).unwrap_or_default(),
        custom_llm_provider: provider.to_owned(),
        error_str: message.clone(),
        status_code: Some(status),
        status_code_is_synthesized: false,
        message: Some(message),
        body: None,
    })
}

// B1112's ProviderBatchCreate over Router.acreate_batch: the model leaves the request and the answer's JSON is the batch
pub(super) struct RouterCreate<'router> {
    pub(super) router: Option<&'router RouterBatchCreate>,
}

#[derive(Debug, thiserror::Error)]
pub(super) enum RouterCreateError {
    #[error("LLM Router not initialized. Ensure models added to proxy.")]
    Missing,
    #[error("acreate_batch() missing 1 required keyword argument: 'model'")]
    Model,
    #[error("the router answered acreate_batch with something other than a batch")]
    Answer,
    #[error(transparent)]
    Convert(Box<ResponseRewriteError>),
    #[error(transparent)]
    Router(Box<GenericError>),
}

impl RouterCreateError {
    // the status of the exception the router raised; the route's own raises are a 500
    pub(super) fn status(&self) -> Option<u16> {
        let Self::Router(error) = self else {
            return None;
        };
        generic_status(error)
    }
}

// the status of the exception a router call raised, when it raised a typed class
pub(in crate::api) fn generic_status(error: &GenericError) -> Option<u16> {
    let GenericError::Failed(failure) = error else {
        return None;
    };
    match &failure.cause {
        FailureCause::Class(class)
        | FailureCause::Messages { class, .. }
        | FailureCause::Hop { class, .. }
        | FailureCause::Context { class, .. } => Some(class.metadata().status_code),
        FailureCause::Passthrough(_) | FailureCause::Argument { .. } => None,
    }
}

impl ProviderBatchCreate for RouterCreate<'_> {
    type Error = RouterCreateError;

    async fn create_batch(&self, mut request: JsonMap) -> Result<BatchObject, RouterCreateError> {
        let router = self.router.ok_or(RouterCreateError::Missing)?;
        let Some(model) = request.remove(MODEL) else {
            return Err(RouterCreateError::Model);
        };
        let group = model.as_str().ok_or(RouterCreateError::Model)?.to_owned();
        let args =
            transcode(&request).map_err(|error| RouterCreateError::Convert(Box::new(error)))?;
        let outcome = Box::pin(router.acreate_batch(&group, args))
            .await
            .map_err(|error| RouterCreateError::Router(Box::new(error)))?;
        match outcome {
            // create_batch's headers read no hidden params yet, so only the batch goes on
            GenericOutcome::Json(json) => split_answer(&json)
                .map(|(batch, _hidden)| batch)
                .map_err(|error| RouterCreateError::Convert(Box::new(error))),
            GenericOutcome::Bytes(_) | GenericOutcome::Stream(_) | GenericOutcome::Http(_) => {
                Err(RouterCreateError::Answer)
            }
        }
    }
}
