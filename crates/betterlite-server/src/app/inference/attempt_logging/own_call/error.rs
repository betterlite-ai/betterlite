use betterlite_logging::logging_privacy::CallbackMetadataError;
use betterlite_sdk::call_wrapper::error::{CallError, plain_error};
use thiserror::Error;

use crate::app::inference::own_call_logging::OwnCallLoggingError;

#[derive(Debug, Error)]
pub(crate) enum OwnCallError {
    #[error("the server this call logs on stopped")]
    ServerGone,
    #[error(transparent)]
    Logging(#[from] OwnCallLoggingError),
    #[error("the request does not read as its logging flags: {0}")]
    Request(#[source] serde_json::Error),
    #[error("the request's logging flags are not valid: {0}")]
    Privacy(#[source] CallbackMetadataError),
    #[error("the attempt's litellm_params were not written: {0}")]
    Stamp(#[source] CallError),
}

// the SDK's callers take a CallError, so the typed cause becomes its message only here
impl From<OwnCallError> for CallError {
    fn from(error: OwnCallError) -> Self {
        match error {
            OwnCallError::Stamp(source) => source,
            other @ (OwnCallError::ServerGone
            | OwnCallError::Logging(_)
            | OwnCallError::Request(_)
            | OwnCallError::Privacy(_)) => Self::from(plain_error(&other.to_string())),
        }
    }
}
