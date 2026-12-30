use std::sync::Arc;

use async_trait::async_trait;
use betterlite_config::sections::batch_provider_cancel::Settings;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::batch_provider_cancel::BatchProviderCancelError;
use betterlite_core::api::batch_provider_cancel::http::DispatchFailure;
use betterlite_core::api::batch_provider_cancel::service::BatchProviderCancel;
use betterlite_core::api::batch_routes::cancel_input;
use betterlite_core::api::response_id_traversal::response_id::{ResponseRewriteError, transcode};
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::batches::records::BatchObject;
use betterlite_provider::vertex_service_dispatch::gateway::Gateway as BatchTransport;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use chrono::Utc;

use crate::api::batch_create_route::provider::{ProviderBatchCall, batch_transport};
use crate::state::ServerState;

// litellm.acancel_batch: the direct branches and the router's acancel_batch executor share this one cancel
pub(super) struct ProviderCancel {
    settings: Settings,
    transport: BatchTransport,
    secrets: LiveSecrets,
    limits: ApiLimits,
}

#[derive(Debug, thiserror::Error)]
pub(super) enum CancelError {
    #[error("acancel_batch() got an unreadable keyword: {0}")]
    Input(Box<serde_json::Error>),
    #[error(transparent)]
    Provider(Box<BatchProviderCancelError<DispatchFailure>>),
}

impl CancelError {
    // the status LiteLLM's raise carries; an unreadable keyword is a TypeError with none
    pub(super) fn status(&self) -> Option<u16> {
        match self {
            Self::Input(_) => None,
            Self::Provider(error) => error.status(),
        }
    }
}

impl ProviderCancel {
    pub(super) fn new(server: &ServerState) -> Self {
        let limits = ApiLimits::default();
        Self {
            settings: server.config.sections.batch_provider_cancel.clone(),
            transport: batch_transport(server, limits),
            secrets: server.shared.live_secrets.clone(),
            limits,
        }
    }

    // acancel_batch(custom_llm_provider=provider, **data)
    pub(super) async fn cancel(
        &self,
        data: &JsonObject,
        provider: &str,
    ) -> Result<BatchObject, CancelError> {
        let input =
            cancel_input(data, provider).map_err(|error| CancelError::Input(Box::new(error)))?;
        let service = BatchProviderCancel {
            // only a Bedrock async-invoke status reads the clock, and no proxy cancel asks for one
            clock: Arc::new(|| Utc::now().timestamp()),
            dispatch: self.transport.clone(),
            limits: self.limits,
            settings: self.settings.clone(),
            secrets: self.secrets.clone(),
        };
        let cancelled = Box::pin(service.run(&input)).await;
        Ok(cancelled
            .map_err(|error| CancelError::Provider(Box::new(error)))?
            .batch)
    }
}

#[async_trait]
impl ProviderBatchCall for ProviderCancel {
    type Error = CancelError;

    async fn call_provider(
        &self,
        data: &JsonObject,
        provider: &str,
    ) -> Result<BatchObject, CancelError> {
        Box::pin(self.cancel(data, provider)).await
    }

    // a lost connection reaches the router as LiteLLM's APIConnectionError, a 500
    fn failure_status(error: &CancelError) -> u16 {
        error.status().unwrap_or(500)
    }

    // acancel_batch is no @client call, so its batch reaches the router with no hidden params
    fn answer(
        batch: &BatchObject,
        _args: &JsonObject,
        _provider: &str,
    ) -> Result<Json, ResponseRewriteError> {
        transcode(batch)
    }
}
