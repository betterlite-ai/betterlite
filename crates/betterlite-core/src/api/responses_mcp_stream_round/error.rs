use thiserror::Error;

use crate::api::response_id_traversal::response_id::ResponseRewriteError;
use crate::api::responses_parameters::error::ResponsesParametersError;

// One provider-stream failure as the iterator saw it: status_code and text of the exception, both optional
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[error("{message}")]
pub struct StreamError {
    pub status_code: Option<u16>,
    pub message: String,
}

#[derive(Debug, Error)]
pub enum RoundError {
    #[error(transparent)]
    Parameters(#[from] ResponsesParametersError),
    #[error(transparent)]
    Rewrite(#[from] ResponseRewriteError),
    #[error(transparent)]
    Stream(#[from] StreamError),
    #[error("{field} must be {expected}")]
    Field {
        field: &'static str,
        expected: &'static str,
    },
}
