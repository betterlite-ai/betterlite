use betterlite_error::error::{ErrorClass, class_message};
use thiserror::Error;

// Every way the RAG query pipeline can fail; a Step error is already mapped once.
#[derive(Debug, Error)]
pub enum RagQueryError {
    #[error("No query found in messages for RAG query")]
    NoQuery,
    #[error("missing required field `{0}`")]
    MissingField(&'static str),
    #[error("`{field}` must be {expected}")]
    Field {
        field: &'static str,
        expected: &'static str,
    },
    #[error("`{field}` is null where a list is required")]
    NullList { field: &'static str },
    #[error("rerank index {index} is out of range for {len} search results")]
    RerankIndex { index: i64, len: usize },
    #[error("asearch() got multiple values for keyword argument '{0}'")]
    DuplicateArgument(String),
    #[error("{}", class_message(.class))]
    Step { class: ErrorClass },
    #[error("the summed response cost overflows the decimal range")]
    CostOverflow,
    #[error("the answer cannot be read as JSON: {0}")]
    Encode(#[from] serde_json::Error),
}
