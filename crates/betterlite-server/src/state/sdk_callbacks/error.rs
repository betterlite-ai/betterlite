use thiserror::Error;

use super::compression::error::BuildError as CompressionBuildError;

#[derive(Debug, Error)]
pub enum SdkCallbackError {
    #[error("the SDK callback list lock is poisoned")]
    Poisoned,
    #[error(transparent)]
    Compression(#[from] CompressionBuildError),
}
