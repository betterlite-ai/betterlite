use betterlite_core::api::fine_tuning_cancel_call::{
    FineTuningCancelDispatch, FineTuningCancelTarget,
};
use betterlite_core::api::fine_tuning_create::{FineTuningCreateDispatch, FineTuningCreateTarget};
use betterlite_core::api::fine_tuning_read::{FineTuningReadDispatch, ReadTarget};
use betterlite_http::proxy::limits::TransportLimits;
use betterlite_http::proxy::outbound::OutboundRequest;
use betterlite_http::proxy::{ProxiedClient, UpstreamResponse};
use betterlite_models::decisions::Json;
use betterlite_openai::fine_tuning::job::{FineTuneJob, decode_fine_tune_job};

use super::error::{FineTuningDispatchError, ResponseOrigin};
use super::provider_error::provider_error;
use super::requests::{WireCall, cancel_call, read_call, request_for};
use super::vertex::VertexTuning;

// The client every native fine-tuning call sends through.
#[derive(Clone)]
pub struct WireDispatch {
    pub client: ProxiedClient,
}

impl WireDispatch {
    async fn send(
        &self,
        request: OutboundRequest,
    ) -> Result<UpstreamResponse, FineTuningDispatchError> {
        let stream = self
            .client
            .send_following(request)
            .await
            .map_err(|source| FineTuningDispatchError::Transport {
                source: Box::new(source),
            })?;
        stream
            .buffered(TransportLimits::DEFAULT.body_bytes)
            .await
            .map_err(|source| FineTuningDispatchError::Transport {
                source: Box::new(source),
            })
    }

    // Sends the request one call builds and keeps the provider's answer when it succeeded.
    async fn exchange(
        &self,
        call: WireCall<'_>,
        integrations: Option<&[Json]>,
    ) -> Result<(UpstreamResponse, bool), FineTuningDispatchError> {
        let (request, is_azure) = request_for(call, integrations)?;
        let response = accepted(self.send(request).await?)?;
        Ok((response, is_azure))
    }
}

fn accepted(response: UpstreamResponse) -> Result<UpstreamResponse, FineTuningDispatchError> {
    if (200..300).contains(&response.status) {
        return Ok(response);
    }
    Err(provider_error(&response, ResponseOrigin::Sdk))
}

// The create call's loose integrations list rides beside the core record, which only takes objects.
#[derive(Clone)]
pub struct CreateDispatch {
    pub inner: WireDispatch,
    pub vertex: VertexTuning,
    pub integrations: Option<Vec<Json>>,
}

impl FineTuningCreateDispatch for CreateDispatch {
    type Error = FineTuningDispatchError;

    async fn create(&self, target: FineTuningCreateTarget) -> Result<FineTuneJob, Self::Error> {
        let call = match &target {
            FineTuningCreateTarget::OpenAi(inner) => WireCall::OpenAiCreate(inner),
            FineTuningCreateTarget::Azure(inner) => WireCall::AzureCreate(inner),
            FineTuningCreateTarget::Vertex(inner) => {
                return self.vertex.create(&self.inner.client, inner).await;
            }
        };
        let (response, is_azure) = self
            .inner
            .exchange(call, self.integrations.as_deref())
            .await?;
        decode_fine_tune_job(&response.body, is_azure)
            .map_err(|source| FineTuningDispatchError::Decode { source })
    }
}

impl FineTuningReadDispatch for WireDispatch {
    type Error = FineTuningDispatchError;

    async fn read(&self, target: ReadTarget<'_>) -> Result<Vec<u8>, Self::Error> {
        let (response, _is_azure) = self.exchange(read_call(&target), None).await?;
        Ok(response.body)
    }
}

impl FineTuningCancelDispatch for WireDispatch {
    type Error = FineTuningDispatchError;

    async fn cancel(&self, target: FineTuningCancelTarget<'_>) -> Result<FineTuneJob, Self::Error> {
        let (response, is_azure) = self.exchange(cancel_call(&target), None).await?;
        decode_fine_tune_job(&response.body, is_azure)
            .map_err(|source| FineTuningDispatchError::Decode { source })
    }
}
