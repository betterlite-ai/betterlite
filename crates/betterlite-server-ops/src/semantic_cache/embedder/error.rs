use std::time::TryFromFloatSecsError;

use betterlite_bedrock::credentials::chain::ChainError;
use betterlite_bedrock::embedding_call::error::EmbeddingCallError;
use betterlite_config::loader::ConfigError;
use betterlite_models::resolution::ResolutionError;
use betterlite_openai::cohere_legacy_embedding::error::CohereLegacyEmbeddingError;
use betterlite_openai::compatible_embedding::error::EmbeddingError;
use betterlite_provider::azure_dispatch::error::AzureProviderError;
use betterlite_provider::data_cloud_dispatch::error::DispatchError as CloudError;
use betterlite_provider::ollama_generate::error::OllamaGenerateError;
use betterlite_provider::operation::OperationError;
use betterlite_provider::prepared::deployment::DeploymentError;
use betterlite_router::semantic_embeddings::EmbeddingFailure;
use betterlite_sdk::call_wrapper::error::class_status;
use betterlite_sdk::router_call_contract::error::GenericError;
use betterlite_tokenizer::count::error::CountError;
use betterlite_tokenizer::engine::error::EngineError;
use thiserror::Error;

use super::super::dispatch::vertex::VertexError;

#[derive(Debug, Error)]
pub(in crate::semantic_cache) enum CallError {
    #[error(transparent)]
    Provider(#[from] Box<EmbeddingError>),
    #[error(transparent)]
    Resolve(#[from] Box<ResolutionError>),
    #[error(transparent)]
    Config(#[from] Box<ConfigError>),
    #[error(transparent)]
    Bedrock(#[from] Box<EmbeddingCallError>),
    #[error(transparent)]
    Credentials(#[from] Box<ChainError>),
    #[error(transparent)]
    Deployment(#[from] Box<DeploymentError>),
    #[error(transparent)]
    Operation(#[from] Box<OperationError>),
    #[error(transparent)]
    Azure(#[from] Box<AzureProviderError>),
    #[error(transparent)]
    Cloud(#[from] Box<CloudError>),
    #[error(transparent)]
    Ollama(#[from] Box<OllamaGenerateError>),
    #[error(transparent)]
    Router(#[from] GenericError),
    #[error("unexpected embedding stream")]
    Stream,
    #[error("the live embedding router is unavailable")]
    Unavailable,
    #[error("unsupported embedding provider {0}")]
    Unsupported(String),
    #[error("invalid embedding timeout")]
    Timeout(#[from] TryFromFloatSecsError),
    #[error("invalid embedding reply")]
    Decode(#[from] serde_json::Error),
    #[error(transparent)]
    Cohere(#[from] Box<CohereLegacyEmbeddingError>),
    #[error(transparent)]
    Tokenizer(#[from] Box<EngineError>),
    #[error("the embedding vocabulary is unavailable")]
    Vocabulary,
    #[error(transparent)]
    Count(#[from] Box<CountError>),
    #[error(transparent)]
    Vertex(#[from] Box<VertexError>),
}

impl EmbeddingFailure for CallError {
    fn status_code(&self) -> Option<u16> {
        match self {
            Self::Provider(error) => error.status_code(),
            Self::Azure(error) => error.status(),
            Self::Cloud(cloud) => match cloud.as_ref() {
                CloudError::Upstream { status, .. } => Some(*status),
                CloudError::Databricks(error) => Some(error.status_code),
                CloudError::SnowflakeException(error) => Some(error.status_code),
                CloudError::Oci(error) => Some(error.status),
                CloudError::Transport(error) => operation_status(error),
                CloudError::Environment { .. }
                | CloudError::FieldType { .. }
                | CloudError::Encode { .. }
                | CloudError::Decode { .. }
                | CloudError::Url { .. }
                | CloudError::Headers { .. }
                | CloudError::Snowflake(_)
                | CloudError::SnowflakeEmbedding(_)
                | CloudError::Stream { .. }
                | CloudError::Handler(_) => None,
            },
            Self::Ollama(error) => error.status(),
            Self::Router(error) => class_status(&error.class()),
            Self::Operation(error) => operation_status(error),
            Self::Bedrock(error) => error.status(),
            Self::Vertex(error) => error.status(),
            Self::Config(_)
            | Self::Credentials(_)
            | Self::Resolve(_)
            | Self::Deployment(_)
            | Self::Timeout(_)
            | Self::Decode(_)
            | Self::Cohere(_)
            | Self::Tokenizer(_)
            | Self::Vocabulary
            | Self::Count(_)
            | Self::Stream
            | Self::Unavailable
            | Self::Unsupported(_) => None,
        }
    }
}

const fn operation_status(error: &OperationError) -> Option<u16> {
    if let OperationError::Provider { response } = error {
        return Some(response.status);
    }
    None
}
