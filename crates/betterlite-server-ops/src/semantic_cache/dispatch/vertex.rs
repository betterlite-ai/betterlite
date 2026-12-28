use std::sync::Arc;
use std::time::Duration;

use betterlite_config::sections::vertex_credential_sources::VertexSettings;
use betterlite_config::sections::vertex_embedding_dispatch::Settings;
use betterlite_config::types::Config;
use betterlite_core::vertex_embedding_dispatch::Defaults;
use betterlite_models::decisions::Extra;
use betterlite_models::params::ParameterError;
use betterlite_openai::embedding::{EmbeddingInput, EmbeddingResponse};
use betterlite_openai::huggingface_rerank::TextTokenCounter as _;
use betterlite_provider::model_hub_dispatch::{HubDispatchError, tokens::Cl100k};
use betterlite_provider::operation::OperationError;
use betterlite_provider::vertex_embedding_binding::adapter::VertexEmbeddingAdapter;
use betterlite_provider::vertex_embedding_binding::{
    VertexEmbeddingError, VertexEmbeddingInput, VertexEmbeddingPrepareError, execute, prepare,
};
use betterlite_tokenizer::count::error::CountError;
use betterlite_vertex::credential_sources::sdk::CredentialClock;
use betterlite_vertex::gemini_embedding_call::error::GeminiEmbeddingCallError;
use betterlite_vertex::gemini_embedding_records::usage::TextTokenCounter;
use betterlite_vertex::token_cache::CredentialCache;
use betterlite_vertex::token_cache::executor::CredentialExecutor;
use betterlite_vertex::token_refresh::CredentialRefresh;
use betterlite_vertex::vertex_text_embeddings::request::map_openai_params;
use thiserror::Error;
use tokio::sync::OnceCell;
use tokio_util::task::TaskTracker;

use super::{CallError, Params, Providers, Reply, embedding_options};

mod tests;

pub struct VertexRuntime {
    cache: Arc<CredentialCache>,
    refresh: CredentialRefresh,
    vertex: VertexSettings,
    embedding: Settings,
    counter: OnceCell<Counter>,
}

struct Counter(Cl100k);

impl TextTokenCounter for Counter {
    fn count_text(&self, model: &str, text: &str) -> Result<u32, CountError> {
        u32::try_from(self.0.count(model, text)?).map_err(|_error| CountError::Overflow)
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
            counter: OnceCell::new(),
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
    #[error(transparent)]
    Counter(#[from] HubDispatchError),
}

impl VertexError {
    pub(in crate::semantic_cache) const fn status(&self) -> Option<u16> {
        match self {
            Self::Call(VertexEmbeddingError::Prediction(error)) => Some(error.status_code()),
            Self::Call(VertexEmbeddingError::EmbedContent(
                GeminiEmbeddingCallError::PostStatus { status, .. },
            )) => Some(*status),
            Self::Unavailable | Self::Prepare(_) | Self::Counter(_) | Self::Call(_) => None,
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
        let counter = runtime
            .counter
            .get_or_try_init(|| async { Cl100k::new().map(Counter) })
            .await
            .map_err(|error| Box::new(VertexError::from(error)))?;
        let adapter = VertexEmbeddingAdapter {
            catalog: &snapshot.catalog,
            cache: &runtime.cache,
            refresh: &runtime.refresh,
            counter,
            pooled: &self.client,
            supplied: None,
        };
        let response = Box::pin(execute(&prepared, &adapter))
            .await
            .map_err(|error| Box::new(VertexError::from(error)))?;
        Ok(serde_json::from_value(serde_json::to_value(
            EmbeddingResponse::from(response),
        )?)?)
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
        self.vertex_parameters(params)?;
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

    fn vertex_parameters(&self, params: &Params) -> Result<(), CallError> {
        if self.drop_params || params.drop_params == Some(true) {
            return Ok(());
        }
        let unsupported = [
            ("user", params.user.is_some()),
            (
                "encoding_format",
                params.encoding_format.as_deref() == Some("base64"),
            ),
        ];
        let names: Vec<_> = unsupported
            .into_iter()
            .filter(|(_, included)| *included)
            .map(|(name, _)| name.to_owned())
            .collect();
        if names.is_empty() {
            return Ok(());
        }
        Err(CallError::from(Box::new(OperationError::Parameters {
            source: ParameterError::Unsupported {
                model: params.model.clone(),
                names,
            },
        })))
    }
}
