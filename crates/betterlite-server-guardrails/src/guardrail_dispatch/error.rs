use betterlite_guardrails::semantic_guard_hook::init::SemanticGuardInitError;
use betterlite_router::semantic_math::MathError;
use betterlite_router::semantic_router::index::RouteIndexError;
use betterlite_semantic::EmbedError;
use tokio::time::error::Elapsed;

#[derive(Debug, thiserror::Error)]
pub enum SemanticError {
    #[error(transparent)]
    Setup(#[from] SemanticGuardInitError),
    #[error("semantic guard threshold must be finite")]
    Threshold,
    #[error("cannot encode semantic guard routes")]
    Encode(#[from] serde_json::Error),
    #[error("cannot index semantic guard routes")]
    Index(#[from] RouteIndexError),
    #[error("semantic guard embedding failed")]
    Embedding(#[from] EmbedError),
    #[error("semantic guard embedding timed out")]
    Timeout(#[from] Elapsed),
    #[error("expected {expected} embedding vectors but received {found}")]
    Count { expected: usize, found: usize },
    #[error("invalid semantic guard embedding: {0}")]
    Vectors(#[from] MathError),
}
