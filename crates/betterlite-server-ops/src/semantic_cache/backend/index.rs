use betterlite_prompts::arguments::json::Json;
use betterlite_prompts::redis_semantic_cache::error::RedisSemanticError;
use betterlite_prompts::valkey_semantic_cache::error::ValkeySemanticError;
use thiserror::Error;

use super::SemanticBackend;

#[derive(Debug, Error)]
pub enum IndexError {
    #[error(transparent)]
    Redis(#[from] RedisSemanticError),
    #[error(transparent)]
    Valkey(#[from] ValkeySemanticError),
}

// The readiness report embeds the probe's display text in its index_info field.
type ReadinessMessage = String;

impl SemanticBackend {
    pub async fn probe_index(&self) -> Result<Option<Json>, IndexError> {
        match self {
            Self::Redis(cache, _) => Ok(Some(cache.index_info().await?)),
            Self::Valkey(cache, _) => Ok(Some(cache.index_info().await?)),
            Self::Qdrant(_, _) => Ok(None),
        }
    }

    pub async fn index_info(&self) -> Option<Result<Json, ReadinessMessage>> {
        match self.probe_index().await {
            Ok(Some(info)) => Some(Ok(info)),
            Ok(None) => None,
            Err(error) => Some(Err(error.to_string())),
        }
    }
}
