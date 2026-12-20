use betterlite_core::api::api_boundaries::ApiLimitError;
use betterlite_core::api::responses_input_messages::error::InputMessagesError;
use betterlite_core::api::responses_tool_namespaces::error::NamespaceToolsError;
use thiserror::Error;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ErrorKind {
    Unavailable,
    Rejected,
    Conversion,
}

#[derive(Debug, Error)]
pub enum RequestValidationError {
    #[error("input item {position} must have a string type")]
    TypeNotText { position: usize },
    #[error("input item {position} has unsupported type {kind}")]
    UnknownType { position: usize, kind: String },
    #[error("input item {position} of type {kind} is invalid: {source}")]
    Invalid {
        position: usize,
        kind: &'static str,
        #[source]
        source: serde_json::Error,
    },
}

#[derive(Debug, Error)]
pub enum CompactionSource {
    #[error(transparent)]
    Json(#[from] serde_json::Error),
    #[error(transparent)]
    Input(#[from] InputMessagesError),
    #[error(transparent)]
    Tools(#[from] NamespaceToolsError),
    #[error(transparent)]
    Limit(#[from] ApiLimitError),
    #[error(transparent)]
    Validation(#[from] RequestValidationError),
}

#[derive(Debug, Error)]
#[error("Context compaction: {reason}")]
pub struct CompactionError {
    pub kind: ErrorKind,
    pub model: String,
    pub reason: String,
    #[source]
    pub source: Option<CompactionSource>,
}
