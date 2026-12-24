use betterlite_guardrails::guardrail_registry::classes::SemanticIndexError;
use betterlite_guardrails::semantic_guard_hook::init::SemanticGuardInitError;
use betterlite_router::semantic_math::MathError;
use betterlite_router::semantic_router::index::RouteIndexError;
use betterlite_semantic::EmbedError;
use tokio::time::error::Elapsed;

#[derive(Debug, thiserror::Error)]
pub enum SemanticError {
    #[error(transparent)]
    Setup(#[from] SemanticGuardInitError),
    #[error(transparent)]
    Index(#[from] SemanticIndexError),
    #[error("semantic guard embedding failed")]
    Embedding(#[from] EmbedError),
    #[error("semantic guard embedding timed out")]
    Timeout(#[from] Elapsed),
    #[error("expected {expected} embedding vectors but received {found}")]
    Count { expected: usize, found: usize },
    #[error("invalid semantic guard embedding: {0}")]
    Vectors(#[from] MathError),
}

pub(super) fn index_failure(error: RouteIndexError) -> SemanticIndexError {
    match error {
        RouteIndexError::TooLarge { limit } => SemanticIndexError::TooLarge { limit },
        RouteIndexError::Read { path, source } => SemanticIndexError::Read { path, source },
        RouteIndexError::UnsupportedExtension { path } => {
            SemanticIndexError::UnsupportedExtension { path }
        }
        RouteIndexError::Json(source) => SemanticIndexError::Json(source),
        RouteIndexError::Yaml(source) => SemanticIndexError::Yaml(Box::new(source)),
        RouteIndexError::MissingConfig => SemanticIndexError::MissingConfig,
        RouteIndexError::NonFiniteThreshold { name } => {
            SemanticIndexError::NonFiniteThreshold { name }
        }
    }
}
