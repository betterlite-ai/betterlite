use betterlite_router::semantic_embeddings::EmbeddingFailure;
use betterlite_sdk::call_wrapper::error::class_status;
use betterlite_sdk::router_call_contract::error::GenericError;
use thiserror::Error;

#[derive(Debug, Error)]
pub(in crate::semantic_cache) enum CallError {
    #[error(transparent)]
    Gateway(#[from] GenericError),
    #[error("unexpected embedding stream")]
    Stream,
    #[error("the embedding executor is unavailable")]
    Unavailable,
    #[error("unexpected gateway embedding reply")]
    Unexpected,
    #[error("invalid embedding reply")]
    Decode(#[from] serde_json::Error),
}

impl EmbeddingFailure for CallError {
    fn status_code(&self) -> Option<u16> {
        match self {
            Self::Gateway(error) => class_status(&error.class()),
            Self::Stream | Self::Unavailable | Self::Unexpected | Self::Decode(_) => None,
        }
    }
}
