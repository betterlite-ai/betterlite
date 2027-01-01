mod error;
pub(super) use self::error::CallError;

use std::fmt::Display;
use std::sync::{Arc, Weak};
use tokio::sync::OnceCell;

use async_trait::async_trait;
use betterlite_models::call_helpers::token_limit::coerce_token_limit;
use betterlite_models::decisions::{Extra, Json};
use betterlite_prompts::arguments::json::Object;
use betterlite_prompts::qdrant_semantic_cache::ports::{
    QdrantEmbedError, QdrantEmbedder as QdrantPort,
};
use betterlite_prompts::redis_semantic_cache::ports::{SemanticEmbedError, SemanticEmbedder};
use betterlite_router::semantic_embedding_inputs::{
    ConfiguredTokenLimits, MetadataMap, ModelListEntry,
};
use betterlite_router::semantic_embeddings::error::{EmbeddingReplyError, SemanticEmbeddingError};
use betterlite_router::semantic_embeddings::redis::redis_embedding;
use betterlite_router::semantic_embeddings::{
    EmbeddingCalls, EmbeddingMode, EmbeddingRequest, EmbeddingRoute, SemanticEmbeddingService,
    SemanticEmbeddingSettings,
};
use betterlite_sdk::router_call_contract::{GenericCallExecutor, GenericOutcome, GenericRequest};
use betterlite_sdk::router_completion::types::AsyncAnswer;
use betterlite_tokenizer::engine::selection::Selector;
use rust_decimal::prelude::ToPrimitive as _;
use serde_json::Number;
use thiserror::Error;

use super::EmbeddingRouter;
use super::reply::Reply;
use super::routed::RoutedEmbeddings;

pub(super) struct RouterEmbedder {
    pub(super) router: Arc<dyn EmbeddingRouter>,
    pub(super) model: String,
    pub(super) limit: Option<i64>,
    pub(super) timeout: f64,
    pub(super) routing: Arc<OnceCell<Weak<dyn RoutedEmbeddings>>>,
    pub(super) selector: Arc<Selector>,
    pub(super) embedding: Arc<OnceCell<Arc<dyn GenericCallExecutor>>>,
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

    async fn direct(&self, args: Extra) -> Result<Reply, CallError> {
        let executor = self.embedding.get().ok_or(CallError::Unavailable)?;
        let answer = executor
            .call(GenericRequest {
                call_type: String::from("aembedding"),
                args,
                logging: None,
                caller: None,
            })
            .await?;
        let GenericOutcome::Json(body) = answer else {
            return Err(CallError::Unexpected);
        };
        Ok(serde_json::from_value(serde_json::to_value(body)?)?)
    }
}

impl EmbeddingCalls for &RouterEmbedder {
    type Response = Reply;
    type Error = CallError;

    async fn embedding(&self, request: &EmbeddingRequest) -> Result<Reply, CallError> {
        self.aembedding(request).await
    }

    async fn aembedding(&self, request: &EmbeddingRequest) -> Result<Reply, CallError> {
        let timeout = serde_json::from_value(serde_json::to_value(request.timeout)?)?;
        let input = Json::Text(request.input.clone());
        match request.route {
            EmbeddingRoute::Direct => {
                let fields = Extra::from([
                    ("model".to_owned(), Json::Text(request.model.clone())),
                    ("input".to_owned(), input),
                    ("timeout".to_owned(), timeout),
                ]);
                self.direct(fields).await
            }
            EmbeddingRoute::Router => {
                let router = self
                    .routing
                    .get()
                    .and_then(Weak::upgrade)
                    .ok_or(CallError::Unavailable)?;
                let cache = Extra::from([
                    ("no-store".to_owned(), Json::Bool(request.cache.no_store)),
                    ("no-cache".to_owned(), Json::Bool(request.cache.no_cache)),
                ]);
                let retries = Json::Number(Number::from(request.num_retries));
                let metadata = serde_json::from_value(serde_json::to_value(&request.metadata)?)?;
                let fields = Extra::from([
                    ("cache".to_owned(), Json::Object(cache)),
                    ("metadata".to_owned(), metadata),
                    ("timeout".to_owned(), timeout),
                    ("num_retries".to_owned(), retries),
                ]);
                let answer = router.embed(&request.model, input, fields).await?;
                let AsyncAnswer::Response(body) = answer else {
                    return Err(CallError::Stream);
                };
                Ok(serde_json::from_value(serde_json::to_value(body)?)?)
            }
        }
    }
}

pub(super) fn metadata_map(
    metadata: Option<&Object>,
) -> Result<Option<MetadataMap>, serde_json::Error> {
    metadata
        .map(|fields| serde_json::to_value(fields).and_then(serde_json::from_value))
        .transpose()
}

fn redis_failure<E>(error: E) -> SemanticEmbedError
where
    E: Display,
{
    SemanticEmbedError::Failed {
        message: error.to_string(),
    }
}

// Redis and Valkey store FLOAT32 vectors, so a finite provider value can overflow here.
fn redis_value(number: f64) -> Result<f32, SemanticEmbedError> {
    number
        .to_f32()
        .filter(|value| value.is_finite())
        .ok_or_else(|| redis_failure("embedding exceeds FLOAT32 range"))
}

#[async_trait]
impl SemanticEmbedder for RouterEmbedder {
    async fn embed(
        &self,
        prompt: &str,
        metadata: Option<&Object>,
    ) -> Result<Vec<f32>, SemanticEmbedError> {
        let fields = metadata_map(metadata).map_err(redis_failure)?;
        let vector = redis_embedding(
            &self.service(),
            prompt,
            fields.as_ref(),
            EmbeddingMode::Async,
        )
        .await
        .map_err(redis_failure)?;
        vector.into_iter().map(redis_value).collect()
    }
}

#[derive(Debug, Error)]
enum QdrantFailure {
    #[error(transparent)]
    Metadata(#[from] serde_json::Error),
    #[error(transparent)]
    Service(#[from] SemanticEmbeddingError<CallError>),
    #[error(transparent)]
    Reply(#[from] EmbeddingReplyError),
}

impl From<QdrantFailure> for QdrantEmbedError {
    fn from(error: QdrantFailure) -> Self {
        let message = if let QdrantFailure::Service(SemanticEmbeddingError::Call(source)) = &error {
            source.to_string()
        } else {
            error.to_string()
        };
        Self::Failed { message }
    }
}

impl QdrantEmbedder {
    async fn vector(
        &self,
        prompt: &str,
        metadata: Option<&Object>,
    ) -> Result<Vec<f64>, QdrantFailure> {
        let service = self.0.service();
        let fields = metadata_map(metadata)?;
        let request = service.prepare(prompt, fields.as_ref()).await?;
        let reply = service.call(&request, EmbeddingMode::Async).await?;
        let first = reply
            .data
            .into_iter()
            .next()
            .ok_or(EmbeddingReplyError::NoVector)?;
        Ok(first.embedding)
    }
}

#[async_trait]
impl QdrantPort for QdrantEmbedder {
    async fn embed(
        &self,
        prompt: &str,
        metadata: Option<&Object>,
    ) -> Result<Vec<f64>, QdrantEmbedError> {
        Ok(self.vector(prompt, metadata).await?)
    }
}
