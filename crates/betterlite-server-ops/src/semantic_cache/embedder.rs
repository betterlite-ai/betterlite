use std::fmt::Display;
use std::sync::{Arc, Weak};
use std::time::TryFromFloatSecsError;
use tokio::sync::OnceCell;

use async_trait::async_trait;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use betterlite_models::call_helpers::token_limit::coerce_token_limit;
use betterlite_models::decisions::{Extra, Json};
use betterlite_openai::compatible_embedding::error::EmbeddingError;
use betterlite_openai::embedding::EmbeddingVector;
use betterlite_prompts::arguments::json::Object;
use betterlite_prompts::qdrant_semantic_cache::ports::{
    QdrantEmbedError, QdrantEmbedder as QdrantPort,
};
use betterlite_prompts::redis_semantic_cache::ports::{SemanticEmbedError, SemanticEmbedder};
use betterlite_provider::azure_dispatch::error::AzureProviderError;
use betterlite_provider::ollama_generate::error::OllamaGenerateError;
use betterlite_router::semantic_embedding_inputs::{
    ConfiguredTokenLimits, MetadataMap, ModelListEntry,
};
use betterlite_router::semantic_embeddings::error::EmbeddingReplyError;
use betterlite_router::semantic_embeddings::redis::redis_embedding;
use betterlite_router::semantic_embeddings::{
    EmbeddedReply, EmbeddingCalls, EmbeddingFailure, EmbeddingMode, EmbeddingRequest,
    EmbeddingRoute, SemanticEmbeddingService, SemanticEmbeddingSettings,
};
use betterlite_sdk::router_completion::ports::Routing;
use betterlite_sdk::router_completion::types::{RouterError, Selection};
use betterlite_tokenizer::engine::selection::Selector;
use rust_decimal::prelude::ToPrimitive as _;
use serde::de::Error as _;
use serde::{Deserialize, Deserializer};
use serde_json::{Number, json};
use thiserror::Error;

use super::EmbeddingRouter;
use super::dispatch::Providers;

pub(super) struct RouterEmbedder {
    pub(super) router: Arc<dyn EmbeddingRouter>,
    pub(super) model: String,
    pub(super) limit: Option<i64>,
    pub(super) timeout: f64,
    pub(super) routing: Arc<OnceCell<Weak<dyn Routing>>>,
    pub(super) selector: Arc<Selector>,
    pub(super) providers: Providers,
}

pub(super) struct QdrantEmbedder(pub(super) RouterEmbedder);

struct Limits(Option<i64>);

impl ConfiguredTokenLimits for Limits {
    fn get_configured_token_limits(&self, _model_name: &str) -> (Option<i64>, Option<i64>) {
        (self.0, None)
    }
}

impl RouterEmbedder {
    fn service(&self) -> SemanticEmbeddingService<Limits, &Self> {
        let deployment = self.router.deployment(&self.model);
        let router = deployment
            .as_ref()
            .map(|row| Limits(coerce_token_limit(row.model_info.get("max_input_tokens"))));
        let list = deployment.as_ref().map(|row| {
            vec![ModelListEntry {
                model_name: Some(row.model_name.clone()),
            }]
        });
        let settings = SemanticEmbeddingSettings {
            embedding_model: self.model.clone(),
            embedding_max_input_tokens: self.limit,
            embedding_timeout: Some(self.timeout),
            default_timeout_seconds: self.timeout,
        };
        SemanticEmbeddingService::new(settings, router, list, self, Arc::clone(&self.selector))
    }
}

#[derive(Debug, Error)]
pub(super) enum CallError {
    #[error(transparent)]
    Provider(#[from] Box<EmbeddingError>),
    #[error(transparent)]
    Azure(#[from] Box<AzureProviderError>),
    #[error(transparent)]
    Ollama(#[from] Box<OllamaGenerateError>),
    #[error(transparent)]
    Router(#[from] Box<RouterError>),
    #[error("the live embedding router is unavailable")]
    Unavailable,
    #[error("unsupported embedding provider {0}")]
    Unsupported(String),
    #[error("invalid embedding timeout")]
    Timeout(#[from] TryFromFloatSecsError),
    #[error("invalid embedding reply")]
    Decode(#[from] serde_json::Error),
}

impl EmbeddingFailure for CallError {
    fn status_code(&self) -> Option<u16> {
        match self {
            Self::Provider(error) => error.status_code(),
            Self::Azure(error) => error.status(),
            Self::Ollama(error) => error.status(),
            Self::Timeout(_)
            | Self::Decode(_)
            | Self::Router(_)
            | Self::Unavailable
            | Self::Unsupported(_) => None,
        }
    }
}

#[derive(Deserialize)]
pub(super) struct Reply {
    pub(super) data: Vec<Vector>,
}

#[derive(Deserialize)]
pub(super) struct Vector {
    #[serde(deserialize_with = "vector")]
    pub(super) embedding: Vec<f64>,
}

fn vector<'de, D: Deserializer<'de>>(input: D) -> Result<Vec<f64>, D::Error> {
    match EmbeddingVector::deserialize(input)? {
        EmbeddingVector::Floats(numbers) => numbers
            .iter()
            .map(Number::as_f64)
            .collect::<Option<_>>()
            .ok_or_else(|| D::Error::custom("invalid embedding number")),
        EmbeddingVector::Base64(encoded) => {
            let bytes = STANDARD.decode(encoded).map_err(D::Error::custom)?;
            let (words, []) = bytes.as_chunks::<4>() else {
                return Err(D::Error::custom("incomplete FLOAT32 embedding"));
            };
            Ok(words
                .iter()
                .map(|word| f64::from(f32::from_le_bytes(*word)))
                .collect())
        }
    }
}

impl EmbeddedReply for Reply {
    fn first_embedding(&self) -> Option<Vec<f64>> {
        self.data.first().map(|row| row.embedding.clone())
    }
}

impl EmbeddingCalls for &RouterEmbedder {
    type Response = Reply;
    type Error = CallError;

    async fn embedding(&self, request: &EmbeddingRequest) -> Result<Reply, CallError> {
        self.aembedding(request).await
    }

    async fn aembedding(&self, request: &EmbeddingRequest) -> Result<Reply, CallError> {
        let params = match request.route {
            EmbeddingRoute::Direct => Extra::new(),
            EmbeddingRoute::Router => {
                let router = self
                    .routing
                    .get()
                    .and_then(Weak::upgrade)
                    .ok_or(CallError::Unavailable)?;
                let fields = serde_json::from_value(json!({
                    "cache":{"no-store":request.cache.no_store,"no-cache":request.cache.no_cache},
                    "metadata":request.metadata,"timeout":request.timeout,"num_retries":request.num_retries,
                }))?;
                let input = Json::Text(request.input.clone());
                let selection = Selection(&request.model, &input, None, &fields, None, None);
                let selected = router.select(&selection).await.map_err(Box::new)?;
                selected.litellm_params
            }
        };
        self.providers.embed(request, params).await
    }
}

pub(super) fn metadata_map(
    metadata: Option<&Object>,
) -> Result<Option<MetadataMap>, serde_json::Error> {
    metadata
        .map(|fields| serde_json::to_value(fields).and_then(serde_json::from_value))
        .transpose()
}

fn redis_failure<E: Display>(error: E) -> SemanticEmbedError {
    SemanticEmbedError::Failed {
        message: error.to_string(),
    }
}

fn qdrant_failure<E: Display>(error: E) -> QdrantEmbedError {
    QdrantEmbedError::Failed {
        message: error.to_string(),
    }
}

#[async_trait]
impl SemanticEmbedder for RouterEmbedder {
    async fn embed(
        &self,
        prompt: &str,
        metadata: Option<&Object>,
    ) -> Result<Vec<f32>, SemanticEmbedError> {
        let fields = metadata_map(metadata).map_err(redis_failure)?;
        let service = self.service();
        let reply = redis_embedding(&service, prompt, fields.as_ref(), EmbeddingMode::Async).await;
        // Redis and Valkey store FLOAT32 vectors, so a finite provider value can overflow here.
        reply
            .map_err(redis_failure)?
            .iter()
            .map(|number| {
                number
                    .to_f32()
                    .filter(|value| value.is_finite())
                    .ok_or_else(|| redis_failure("embedding exceeds FLOAT32 range"))
            })
            .collect()
    }
}

#[async_trait]
impl QdrantPort for QdrantEmbedder {
    async fn embed(
        &self,
        prompt: &str,
        metadata: Option<&Object>,
    ) -> Result<Vec<f64>, QdrantEmbedError> {
        let service = self.0.service();
        let fields = metadata_map(metadata).map_err(qdrant_failure)?;
        let request = service
            .prepare(prompt, fields.as_ref())
            .await
            .map_err(qdrant_failure)?;
        let reply = service
            .call(&request, EmbeddingMode::Async)
            .await
            .map_err(qdrant_failure)?;
        reply
            .data
            .into_iter()
            .next()
            .map(|row| row.embedding)
            .ok_or_else(|| qdrant_failure(EmbeddingReplyError::NoVector))
    }
}
