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
pub enum CompactionSource {
    #[error(transparent)]
    Json(#[from] serde_json::Error),
    #[error(transparent)]
    Input(#[from] InputMessagesError),
    #[error(transparent)]
    Tools(#[from] NamespaceToolsError),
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
