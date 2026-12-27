use std::sync::Arc;
use std::time::{Duration, TryFromFloatSecsError};

use async_trait::async_trait;
use betterlite_http::proxy::ProxiedClient;
use betterlite_models::call_helpers::token_limit::coerce_token_limit;
use betterlite_models::decisions::{Extra, Json};
use betterlite_openai::compatible_embedding::error::EmbeddingError;
use betterlite_openai::compatible_embedding::{EmbeddingPlan, Mode, request_body, send_embedding};
use betterlite_openai::compatible_wire::{EndpointType, validate_environment};
use betterlite_prompts::arguments::json::Object;
use betterlite_prompts::qdrant_semantic_cache::ports::{
    QdrantEmbedError, QdrantEmbedder as QdrantPort,
};
use betterlite_prompts::redis_semantic_cache::ports::{SemanticEmbedError, SemanticEmbedder};
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use betterlite_router::semantic_embedding_inputs::{
    ConfiguredTokenLimits, MetadataMap, ModelListEntry,
};
use betterlite_router::semantic_embeddings::error::{EmbeddingReplyError, SemanticEmbeddingError};
use betterlite_router::semantic_embeddings::redis::redis_embedding;
use betterlite_router::semantic_embeddings::{
    EmbeddedReply, EmbeddingCalls, EmbeddingFailure, EmbeddingMode, EmbeddingRequest,
    EmbeddingRoute, SemanticEmbeddingService, SemanticEmbeddingSettings,
};
use betterlite_tokenizer::engine::selection::Selector;
use rust_decimal::prelude::ToPrimitive as _;
use secrecy::SecretString;
use serde::Deserialize;
use thiserror::Error;

use super::EmbeddingRouter;

pub(super) struct RouterEmbedder {
    pub(super) router: Arc<dyn EmbeddingRouter>,
    pub(super) model: String,
    pub(super) limit: Option<i64>,
    pub(super) timeout: f64,
    pub(super) client: ProxiedClient,
    pub(super) selector: Arc<Selector>,
    pub(super) base: Option<String>,
    pub(super) key: Option<SecretString>,
}

pub(super) struct QdrantEmbedder(pub(super) RouterEmbedder);

struct Limits(Option<i64>);

impl ConfiguredTokenLimits for Limits {
    fn get_configured_token_limits(&self, _model_name: &str) -> (Option<i64>, Option<i64>) {
        (self.0, None)
    }
}

struct Calls<'call> {
    settings: &'call RouterEmbedder,
    deployment: Option<DeploymentSpec>,
}

impl RouterEmbedder {
    fn service(&self) -> SemanticEmbeddingService<Limits, Calls<'_>> {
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
        SemanticEmbeddingService::new(
            settings,
            router,
            list,
            Calls {
                settings: self,
                deployment,
            },
            Arc::clone(&self.selector),
        )
    }
}

#[derive(Debug, Error)]
pub(super) enum CallError {
    #[error(transparent)]
    Provider(#[from] Box<EmbeddingError>),
    #[error("invalid embedding timeout")]
    Timeout(#[from] TryFromFloatSecsError),
    #[error("invalid embedding reply")]
    Decode(#[from] serde_json::Error),
}

impl EmbeddingFailure for CallError {
    fn status_code(&self) -> Option<u16> {
        match self {
            Self::Provider(error) => error.status_code(),
            Self::Timeout(_) | Self::Decode(_) => None,
        }
    }
}

#[derive(Deserialize)]
struct Reply {
    data: Vec<Vector>,
}

#[derive(Deserialize)]
struct Vector {
    embedding: Vec<f64>,
}

impl EmbeddedReply for Reply {
    fn first_embedding(&self) -> Option<Vec<f64>> {
        self.data.first().map(|row| row.embedding.clone())
    }
}

impl EmbeddingCalls for Calls<'_> {
    type Response = Reply;
    type Error = CallError;

    async fn embedding(&self, request: &EmbeddingRequest) -> Result<Reply, CallError> {
        self.aembedding(request).await
    }

    async fn aembedding(&self, request: &EmbeddingRequest) -> Result<Reply, CallError> {
        let params = match request.route {
            EmbeddingRoute::Router => self.deployment.as_ref().map(|row| &row.litellm_params),
            EmbeddingRoute::Direct => None,
        };
        let text = |field: &str| match params?.get(field)? {
            Json::Text(value) => Some(value.as_str()),
            Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_) => None,
        };
        let name = text("model").unwrap_or(&request.model);
        let model = name.strip_prefix("openai/").unwrap_or(name);
        let base = text("api_base").or(self.settings.base.as_deref());
        let key = text("api_key").map(SecretString::from);
        let (url, headers) = validate_environment(
            key.as_ref().or(self.settings.key.as_ref()),
            embedding_base(model, base),
            EndpointType::Embeddings,
            None,
            false,
        )
        .map_err(|error| Box::new(EmbeddingError::from(error)))?;
        // The provider transport has neither retries nor a cache. Router metadata stays off the wire.
        let input = Json::Text(request.input.clone());
        let plan = EmbeddingPlan {
            url,
            headers,
            data: request_body(model.to_owned(), &input, Extra::new()),
            input,
            timeout: Duration::try_from_secs_f64(request.timeout)?,
            mode: Mode::Async,
        };
        let reply = send_embedding(&self.settings.client, &plan)
            .await
            .map_err(Box::new)?;
        Ok(serde_json::from_value(serde_json::to_value(reply)?)?)
    }
}

pub(super) fn metadata_map(
    metadata: Option<&Object>,
) -> Result<Option<MetadataMap>, serde_json::Error> {
    metadata
        .map(|fields| serde_json::to_value(fields).and_then(serde_json::from_value))
        .transpose()
}

#[derive(Debug, Error)]
enum VectorError {
    #[error(transparent)]
    Metadata(#[from] serde_json::Error),
    #[error(transparent)]
    Service(#[from] Box<SemanticEmbeddingError<CallError>>),
    #[error(transparent)]
    Reply(#[from] EmbeddingReplyError),
}

#[derive(Clone, Copy)]
enum EmbeddingPath {
    Redis,
    Qdrant,
}

impl EmbeddingPath {
    async fn vector(
        self,
        embedder: &RouterEmbedder,
        prompt: &str,
        metadata: Option<&Object>,
    ) -> Result<Vec<f64>, VectorError> {
        let fields = metadata_map(metadata)?;
        let service = embedder.service();
        let mode = EmbeddingMode::Async;
        match self {
            Self::Redis => Ok(redis_embedding(&service, prompt, fields.as_ref(), mode)
                .await
                .map_err(Box::new)?),
            // Only Redis wraps missing vectors and call failures in a second error.
            Self::Qdrant => {
                let request = service
                    .prepare(prompt, fields.as_ref())
                    .await
                    .map_err(Box::new)?;
                let reply = service.call(&request, mode).await.map_err(Box::new)?;
                let row = reply
                    .data
                    .into_iter()
                    .next()
                    .ok_or(EmbeddingReplyError::NoVector)?;
                Ok(row.embedding)
            }
        }
    }
}

impl From<VectorError> for SemanticEmbedError {
    fn from(error: VectorError) -> Self {
        Self::Failed {
            message: error.to_string(),
        }
    }
}

// Redis and Valkey store FLOAT32 vectors, so a finite provider value can overflow at this boundary.
fn redis_vector(values: &[f64]) -> Result<Vec<f32>, SemanticEmbedError> {
    values
        .iter()
        .map(|number| {
            number
                .to_f32()
                .filter(|value| value.is_finite())
                .ok_or_else(|| SemanticEmbedError::Failed {
                    message: "embedding exceeds FLOAT32 range".to_owned(),
                })
        })
        .collect()
}

#[async_trait]
impl SemanticEmbedder for RouterEmbedder {
    async fn embed(
        &self,
        prompt: &str,
        metadata: Option<&Object>,
    ) -> Result<Vec<f32>, SemanticEmbedError> {
        redis_vector(&EmbeddingPath::Redis.vector(self, prompt, metadata).await?)
    }
}

#[async_trait]
impl QdrantPort for QdrantEmbedder {
    async fn embed(
        &self,
        prompt: &str,
        metadata: Option<&Object>,
    ) -> Result<Vec<f64>, QdrantEmbedError> {
        EmbeddingPath::Qdrant
            .vector(&self.0, prompt, metadata)
            .await
            .map_err(|error| QdrantEmbedError::Failed {
                message: error.to_string(),
            })
    }
}

// A named provider needs its own endpoint before any credentials can be sent.
pub(super) fn embedding_base<'base>(model: &str, base: Option<&'base str>) -> Option<&'base str> {
    match base {
        Some(url) => Some(url.trim_end_matches('/')),
        None if model.contains('/') => None,
        None => Some("https://api.openai.com/v1"),
    }
}
