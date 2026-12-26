use async_trait::async_trait;
use betterlite_config::sections::batch_provider_read::Settings;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::batch_provider_create::http::BatchTransport;
use betterlite_core::api::batch_provider_read::error::BatchProviderReadError;
use betterlite_core::api::batch_provider_read::http::DispatchFailure;
use betterlite_core::api::batch_provider_read::{BatchProviderRead, BatchProviderReadInput};
use betterlite_core::api::batch_read_routes::input::read_input;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::batches::records::BatchObject;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;

use crate::api::batch_create_route::provider::{ProviderBatchCall, batch_transport};
use crate::state::ServerState;

// litellm.aretrieve_batch: the direct branches and the router's aretrieve_batch executor share this one read
pub(super) struct ProviderRead {
    settings: Settings,
    transport: BatchTransport,
    secrets: LiveSecrets,
    limits: ApiLimits,
}

#[derive(Debug, thiserror::Error)]
pub(super) enum ReadError {
    #[error("aretrieve_batch() got an unreadable keyword: {0}")]
    Input(Box<serde_json::Error>),
    #[error(transparent)]
    Provider(Box<BatchProviderReadError<DispatchFailure>>),
}

impl ReadError {
    // the status LiteLLM's raise carries; an unreadable keyword is a TypeError with none
    pub(super) fn status(&self) -> Option<u16> {
        match self {
            Self::Input(_) => None,
            Self::Provider(error) => error.status(),
        }
    }
}

impl ProviderRead {
    pub(super) fn new(server: &ServerState) -> Self {
        let limits = ApiLimits::default();
        Self {
            settings: server.config.sections.batch_provider_read.clone(),
            transport: batch_transport(server, limits),
            secrets: server.shared.live_secrets.clone(),
            limits,
        }
    }

    // aretrieve_batch(custom_llm_provider=provider, **data)
    pub(super) async fn read(
        &self,
        data: &JsonObject,
        provider: &str,
    ) -> Result<BatchObject, ReadError> {
        let input =
            read_input(data, provider).map_err(|error| ReadError::Input(Box::new(error)))?;
        self.retrieve(&input).await
    }

    pub(super) async fn retrieve(
        &self,
        input: &BatchProviderReadInput,
    ) -> Result<BatchObject, ReadError> {
        let service = BatchProviderRead {
            dispatch: self.transport.clone(),
            limits: self.limits,
            settings: self.settings.clone(),
            secrets: self.secrets.clone(),
        };
        let read = Box::pin(service.run(input)).await;
        Ok(read
            .map_err(|error| ReadError::Provider(Box::new(error)))?
            .batch)
    }
}

#[async_trait]
impl ProviderBatchCall for ProviderRead {
    type Error = ReadError;

    async fn call_provider(
        &self,
        data: &JsonObject,
        provider: &str,
    ) -> Result<BatchObject, ReadError> {
        Box::pin(self.read(data, provider)).await
    }

    // a lost connection reaches the router as LiteLLM's APIConnectionError, a 500
    fn failure_status(error: &ReadError) -> u16 {
        error.status().unwrap_or(500)
    }
}
