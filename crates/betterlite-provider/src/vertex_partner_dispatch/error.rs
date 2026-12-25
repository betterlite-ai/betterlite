use betterlite_core::api::realtime_connect::token::VertexTokenError;
use betterlite_vertex::model_policy::error::VertexAiError;
use betterlite_vertex::token_cache::error::CredentialCacheError;
use thiserror::Error;

// Why a partner completion stopped before its handler answered, so the chat seam keeps each cause typed
#[derive(Debug, Error)]
pub enum VertexPartnerCompletionError {
    #[error(transparent)]
    Configured(#[from] VertexTokenError),
    #[error(transparent)]
    Credentials(#[from] CredentialCacheError),
    #[error(transparent)]
    Prepare(#[from] VertexPartnerPrepareError),
    #[error(transparent)]
    Execute(#[from] VertexAiError),
}

// The stage that refused the call before a handler ran; every stage keeps its own VertexAiError text and status
#[derive(Debug, Error)]
pub enum VertexPartnerPrepareError {
    #[error(transparent)]
    Flag(VertexAiError),
    #[error(transparent)]
    Model(VertexAiError),
    #[error(transparent)]
    Target(VertexAiError),
}
