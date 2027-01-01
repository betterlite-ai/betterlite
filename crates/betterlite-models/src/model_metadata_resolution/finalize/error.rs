use crate::error::ModelsError;

#[derive(Debug, thiserror::Error)]
pub enum FinalizeError {
    #[error("result JSON: {0}")]
    Entry(#[source] serde_json::Error),
    #[error("fallback generalizations: {0}")]
    Generalizations(#[source] ModelsError),
}
