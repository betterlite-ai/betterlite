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
use betterlite_core::api::batch_route_support::provider::ProviderBatchCreate;
use betterlite_core::api::response_id_traversal::response_id::{ResponseRewriteError, transcode};
use betterlite_error::error::ErrorClass;
use betterlite_error::openai::{OpenaiExceptionInput, map_openai_exception};
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_models::resolution::CatalogTables;
use betterlite_openai::api::batch_records::WireDecodeLimits;
use betterlite_openai::batches::records::BatchObject;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_sdk::router_batch_create::RouterBatchCreate;
use betterlite_sdk::router_call_contract::error::{FailureCause, GenericError};
use betterlite_sdk::router_call_contract::{GenericCallExecutor, GenericOutcome, GenericRequest};
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;

use crate::state::ServerState;

const MODEL: &str = "model";
const PROVIDER: &str = "custom_llm_provider";

// litellm.acreate_batch: the direct branches and the router's acreate_batch executor share this one create
pub(super) struct ProviderCreate {
    pub(super) settings: Settings,
    pub(super) transport: BatchTransport,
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
    #[error(transparent)]
    Encode(Box<ResponseRewriteError>),
}

impl CreateError {
    // the status LiteLLM's raise carries: the provider's own, a bad provider 400, anything else 500
    pub(super) fn status(&self) -> u16 {
        match self {
            Self::Input(error) => error.as_ref().status(),
            Self::Provider(error) => error.as_ref().status_code(),
            Self::Encode(_) => 500,
        }
    }
}

impl ProviderCreate {
    pub(super) fn new(server: &ServerState) -> Self {
        let limits = ApiLimits::default();
        let sections = &server.config.sections;
        Self {
            settings: sections.batch_provider_create.clone(),
            transport: BatchTransport {
                client: server.shared.client.clone(),
                xai: sections.xai_identity.clone(),
                limits: WireDecodeLimits {
                    max_json_bytes: limits.max_json_bytes,
                    max_event_bytes: limits.max_event_bytes,
                    max_items: limits.max_items,
                },
            },
            tables: CatalogTables::new(Arc::clone(&server.shared.bundled_catalog)),
            secrets: server.shared.live_secrets.clone(),
            limits,
        }
    }

    // acreate_batch(custom_llm_provider=provider, **data): its keywords are read by name, every other key stays behind
    pub(super) async fn create(
        &self,
        data: &JsonObject,
        provider: &str,
    ) -> Result<BatchObject, CreateError> {
        let input =
            create_input(data, provider).map_err(|error| CreateError::Input(Box::new(error)))?;
        let resolution = self.tables.context();
        let service = BatchProviderCreate {
            settings: self.settings.clone(),
            resolution: &resolution,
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

// the acreate_batch call type Router._acreate_batch runs over the deployment's merged map
pub(super) struct CreateExecutor {
    pub(super) provider: Arc<ProviderCreate>,
}

#[async_trait]
impl GenericCallExecutor for CreateExecutor {
    async fn call(&self, request: GenericRequest) -> Result<GenericOutcome, GenericError> {
        let args = &request.args;
        let provider = text_of(args, PROVIDER).unwrap_or_else(|| DEFAULT_PROVIDER.to_owned());
        let created = Box::pin(self.provider.create(args, &provider)).await;
        let answer = created.and_then(|batch| {
            transcode::<BatchObject, Json>(&batch)
                .map_err(|error| CreateError::Encode(Box::new(error)))
        });
        match answer {
            Ok(json) => Ok(GenericOutcome::Json(json)),
            Err(error) => Err(GenericError::from(provider_class(&error, args, &provider))),
        }
    }
}

// the exception the router's retry and cooldown checks read, typed from the status the create failed with
fn provider_class(error: &CreateError, args: &JsonObject, provider: &str) -> ErrorClass {
    let message = error.to_string();
    map_openai_exception(&OpenaiExceptionInput {
        model: text_of(args, MODEL).unwrap_or_default(),
        custom_llm_provider: provider.to_owned(),
        error_str: message.clone(),
        status_code: Some(error.status()),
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
        let GenericError::Failed(failure) = error.as_ref() else {
            return None;
        };
        match &failure.cause {
            FailureCause::Class(class)
            | FailureCause::Messages { class, .. }
            | FailureCause::Hop { class, .. } => Some(class.metadata().status_code),
            FailureCause::Passthrough(_) | FailureCause::Argument { .. } => None,
        }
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
            GenericOutcome::Json(json) => {
                transcode(&json).map_err(|error| RouterCreateError::Convert(Box::new(error)))
            }
            GenericOutcome::Bytes(_) | GenericOutcome::Stream(_) | GenericOutcome::Http(_) => {
                Err(RouterCreateError::Answer)
            }
        }
    }
}
