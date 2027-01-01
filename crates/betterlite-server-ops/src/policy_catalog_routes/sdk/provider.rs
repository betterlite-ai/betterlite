use std::sync::Arc;
use std::time::Instant;

use async_trait::async_trait;
use betterlite_core::operation::chat::{
    ChatCall, ChatCallInput, ChatCompletionAnswer, ChatFailure, ChatStreamAnswer,
};
use betterlite_http::proxy::ProxiedClient;
use betterlite_models::controls::control_options::ControlOptions;
use betterlite_models::identity::provider_id::ProviderId;
use betterlite_models::source::derived::CatalogDerived;
use betterlite_models::source::{CatalogSnapshot, CatalogStore};
use betterlite_openai::chat::{ChatRequest, execution::ChatError};
use betterlite_openai::openai_base_config::CatalogCapabilities;
use betterlite_provider::azure_dispatch::call::Composition;
use betterlite_provider::operation::{
    ChatOperation, OperationError, OperationRequest, OperationResult,
};
use betterlite_provider::prepared::deployment::Deployment;
use betterlite_provider::provider::Provider;

pub(super) struct ProviderChat {
    pub(super) client: ProxiedClient,
    pub(super) composition: Arc<Composition>,
    pub(super) model_cost: Arc<CatalogStore>,
    // the store's append-only chat and text sets in the shape the OpenAI config reads, copied once per snapshot
    pub(super) sets: CatalogDerived<CatalogCapabilities>,
}

impl ProviderChat {
    pub(super) fn capabilities(&self, snapshot: &Arc<CatalogSnapshot>) -> Arc<CatalogCapabilities> {
        let grown = self.model_cost.model_sets(snapshot);
        self.sets.get(snapshot, |_, _| CatalogCapabilities {
            chat_models: grown.openai_chat.clone(),
            text_models: grown.openai_text_completion.clone(),
        })
    }
}

// Explicit prefixes precede both completion sets in get_llm_provider.
pub(super) fn completion_provider(sets: &CatalogCapabilities, model: &str) -> Option<&'static str> {
    if let Some((prefix, _)) = model.split_once('/')
        && prefix.parse::<ProviderId>().is_ok()
    {
        return None;
    }
    if sets.chat_models.contains(model) {
        return Some("openai");
    }
    if sets.text_models.contains(model) {
        return Some("text-completion-openai");
    }
    None
}

fn failure(error: OperationError) -> ChatFailure {
    if let OperationError::Provider { response } = error {
        return ChatFailure::Route(ChatError::Provider { response });
    }
    ChatFailure::Internal {
        message: error.to_string(),
    }
}

#[async_trait]
impl ChatCall for ProviderChat {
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
        let adapter =
            Provider::from_deployment(&call.deployment, &self.composition).map_err(failure)?;
        let mut target = Deployment::from_chat(&call.deployment);
        target.max_retries = Some(0);
        let chat = ChatOperation {
            request: call.request.clone(),
            model: target.model.clone(),
            control,
        };
        let request = OperationRequest::Chat(Box::new(chat));
        let capabilities = self.capabilities(&self.model_cost.load());
        let prepared = adapter
            .prepare(&request, &target, &capabilities)
            .map_err(failure)?;
        let start = Instant::now();
        let raw = adapter
            .execute(&self.client, &prepared, &target)
            .await
            .map_err(failure)?;
        let upstream_time = start.elapsed();
        let upstream_headers = raw.headers().clone();
        let OperationResult::Chat(answer) = adapter.decode(&prepared, raw).map_err(failure)? else {
            return Err(ChatFailure::Mismatched);
        };
        let body = serde_json::to_vec(&answer)
            .map_err(|source| ChatFailure::Route(ChatError::Encode { source }))?;
        Ok(ChatCompletionAnswer {
            upstream_time,
            upstream_headers,
            body,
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
