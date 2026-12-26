use async_trait::async_trait;
use betterlite_core::operation::chat::{
    ChatCall, ChatCallInput, ChatCompletionAnswer, ChatFailure, ChatStreamAnswer,
};
use betterlite_http::proxy::ProxiedClient;
use betterlite_models::controls::control_options::ControlOptions;
use betterlite_openai::chat::ChatRequest;
use betterlite_openai::openai_base_config::CatalogCapabilities;
use betterlite_provider::anthropic_dispatch::AnthropicResult;
use betterlite_provider::anthropic_dispatch::gateway::runtime::AnthropicRuntime;
use betterlite_provider::azure_dispatch::call::Composition;
use betterlite_provider::operation::{ChatOperation, OperationRequest, OperationResult};
use betterlite_provider::prepared::deployment::Deployment;
use betterlite_provider::provider::Provider;
use std::sync::Arc;
use std::time::Instant;

pub(super) struct Calls {
    pub(super) client: ProxiedClient,
    pub(super) composition: Arc<Composition>,
    pub(super) anthropic: Option<Arc<AnthropicRuntime>>,
    pub(super) catalog: CatalogCapabilities,
}
#[async_trait]
impl ChatCall for Calls {
    fn prepare(&self, request: &ChatRequest) -> Result<ControlOptions, ChatFailure> {
        if request.stream {
            return Err(ChatFailure::Mismatched);
        }
        Ok(ControlOptions::default())
    }
    async fn complete(
        &self,
        call: ChatCallInput<'_>,
        control: ControlOptions,
    ) -> Result<ChatCompletionAnswer, ChatFailure> {
        let provider = Provider::from_deployment(&call.deployment, &self.composition)
            .map_err(|_error| ChatFailure::Mismatched)?;
        let mut deployment = Deployment::from_chat(&call.deployment);
        deployment.anthropic.clone_from(&self.anthropic);
        let operation = OperationRequest::Chat(Box::new(ChatOperation {
            model: deployment.model.clone(),
            request: call.request.clone(),
            control,
        }));
        let prepared = provider
            .prepare(&operation, &deployment, &self.catalog)
            .map_err(|_error| ChatFailure::Mismatched)?;
        let start = Instant::now();
        let upstream = provider
            .execute(&self.client, &prepared, &deployment)
            .await
            .map_err(|_error| ChatFailure::Mismatched)?;
        let upstream_headers = upstream.headers().clone();
        let answer = provider
            .decode(&prepared, upstream)
            .map_err(|_error| ChatFailure::Mismatched)?;
        let body = encode(answer)?;
        Ok(ChatCompletionAnswer {
            body,
            upstream_headers,
            upstream_time: start.elapsed(),
        })
    }
    async fn stream(
        &self,
        _call: ChatCallInput<'_>,
        _control: ControlOptions,
    ) -> Result<ChatStreamAnswer, ChatFailure> {
        Err(ChatFailure::Mismatched)
    }
}

fn encode(answer: OperationResult) -> Result<Vec<u8>, ChatFailure> {
    let encoded = if let OperationResult::Chat(reply) = answer {
        serde_json::to_vec(&reply)
    } else if let OperationResult::Anthropic(AnthropicResult::Reply(reply)) = answer {
        serde_json::to_vec(&reply)
    } else {
        return Err(ChatFailure::Mismatched);
    };
    encoded.map_err(|_error| ChatFailure::Mismatched)
}

mod tests;
