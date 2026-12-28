use std::sync::Arc;
use std::time::Duration;

use betterlite_config::sections::vertex_credential_sources::VertexSettings;
use betterlite_config::sections::vertex_embedding_dispatch::Settings;
use betterlite_config::types::Config;
use betterlite_core::vertex_embedding_dispatch::Defaults;
use betterlite_models::decisions::Extra;
use betterlite_openai::embedding::{EmbeddingInput, EmbeddingResponse};
use betterlite_provider::vertex_embedding_binding::adapter::VertexEmbeddingAdapter;
use betterlite_provider::vertex_embedding_binding::{
    VertexEmbeddingError, VertexEmbeddingInput, VertexEmbeddingPrepareError,
    VertexEmbeddingPrepared, execute, prepare,
};
use betterlite_tokenizer::count::error::CountError;
use betterlite_vertex::credential_sources::sdk::CredentialClock;
use betterlite_vertex::gemini_embedding_call::error::GeminiEmbeddingCallError;
use betterlite_vertex::gemini_embedding_records::usage::TextTokenCounter;
use betterlite_vertex::token_cache::CredentialCache;
use betterlite_vertex::token_cache::executor::CredentialExecutor;
use betterlite_vertex::token_refresh::CredentialRefresh;
use betterlite_vertex::vertex_text_embeddings::request::map_openai_params;
use futures_util::FutureExt as _;
use thiserror::Error;
use tokio_util::task::TaskTracker;

use super::{CallError, Params, Providers, Reply, embedding_options};

pub struct VertexRuntime {
    cache: Arc<CredentialCache>,
    refresh: CredentialRefresh,
    vertex: VertexSettings,
    embedding: Settings,
}

struct Counter(u32);

impl TextTokenCounter for Counter {
    fn count_text(&self, _model: &str, _text: &str) -> Result<u32, CountError> {
        Ok(self.0)
    }
}

impl VertexRuntime {
    #[must_use]
    pub fn new(
        config: &Config,
        clock: Arc<dyn CredentialClock>,
        executor: Arc<dyn CredentialExecutor>,
        tasks: TaskTracker,
    ) -> Self {
        let cache = Arc::new(CredentialCache::new(clock, executor));
        Self {
            refresh: CredentialRefresh::new(Arc::clone(&cache), tasks),
            cache,
            vertex: config.sections.vertex_credential_sources.clone(),
            embedding: config.sections.vertex_embedding_dispatch.clone(),
        }
    }
}

#[derive(Debug, Error)]
pub(in crate::semantic_cache) enum VertexError {
    #[error("the semantic Vertex embedding runtime is unavailable")]
    Unavailable,
    #[error(transparent)]
    Prepare(#[from] VertexEmbeddingPrepareError),
    #[error(transparent)]
    Call(#[from] VertexEmbeddingError),
}

impl VertexError {
    pub(in crate::semantic_cache) const fn status(&self) -> Option<u16> {
        match self {
            Self::Call(VertexEmbeddingError::Prediction(error)) => Some(error.status_code()),
            Self::Call(VertexEmbeddingError::EmbedContent(
                GeminiEmbeddingCallError::PostStatus { status, .. },
            )) => Some(*status),
            Self::Unavailable | Self::Prepare(_) | Self::Call(_) => None,
        }
    }
}

impl Providers {
    pub(super) async fn vertex_embed(
        &self,
        params: &Params,
        args: &Extra,
    ) -> Result<Reply, CallError> {
        let runtime = self
            .vertex
            .as_ref()
            .ok_or_else(|| Box::new(VertexError::Unavailable))?;
        let request = self.vertex_request(params, args)?;
        let snapshot = self.tables.model_cost.load();
        let defaults = Defaults {
            vertex: &runtime.vertex,
            embedding: &runtime.embedding,
        };
        let prepared = prepare(request, defaults, &snapshot.catalog)
            .map_err(|error| Box::new(VertexError::from(error)))?;
        let counter = self.vertex_counter(&prepared, &params.input).await?;
        let adapter = VertexEmbeddingAdapter {
            catalog: &snapshot.catalog,
            cache: &runtime.cache,
            refresh: &runtime.refresh,
            counter: &counter,
            pooled: &self.client,
            supplied: None,
        };
        let response = execute(&prepared, &adapter)
            .boxed()
            .await
            .map_err(|error| Box::new(VertexError::from(error)))?;
        Ok(serde_json::from_value(serde_json::to_value(
            EmbeddingResponse::from(response),
        )?)?)
    }

    async fn vertex_counter(
        &self,
        prepared: &VertexEmbeddingPrepared,
        prompt: &str,
    ) -> Result<Counter, CallError> {
        let counter = if matches!(prepared, VertexEmbeddingPrepared::EmbedContent(_)) {
            let engine = self.tokens.encoding().await?.clone();
            let text = prompt.to_owned();
            let size = self
                .tokens
                .run(move || engine.encode(&text).map(|ids| ids.len()))
                .await
                .map_err(Box::new)?
                .map_err(Box::new)?;
            Counter(u32::try_from(size).map_err(|_error| Box::new(CountError::Overflow))?)
        } else {
            Counter(0)
        };
        Ok(counter)
    }

    fn vertex_request(
        &self,
        params: &Params,
        args: &Extra,
    ) -> Result<VertexEmbeddingInput, CallError> {
        let names = [
            "input_type",
            "task_type",
            "title",
            "vertex_project",
            "vertex_ai_project",
            "vertex_location",
            "vertex_ai_location",
            "vertex_credentials",
            "vertex_ai_credentials",
            "use_psc_endpoint_format",
            "image",
            "video",
            "autoTruncate",
            "labels",
        ];
        let (mut optional_params, native) =
            map_openai_params(args, Extra::new(), embedding_options(args, &names));
        optional_params.extend(native);
        let mut headers = params.headers.clone().unwrap_or_default();
        headers.extend(params.extra_headers.clone().unwrap_or_default());
        Ok(VertexEmbeddingInput {
            model: params.model.clone(),
            input: EmbeddingInput::Text(params.input.clone()),
            optional_params,
            litellm_params: Some(embedding_options(args, &["metadata", "litellm_metadata"])),
            api_key: params.api_key.clone(),
            api_base: params.api_base.clone(),
            pinned: None,
            extra_headers: headers,
            timeout: Some(Duration::try_from_secs_f64(params.timeout)?),
            aembedding: true,
        })
    }
}
