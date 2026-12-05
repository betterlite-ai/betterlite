use std::error::Error as StdError;
use std::fmt;

use betterlite_error::facts::ExceptionCheckers;
use betterlite_router::semantic_math::MathError;
use betterlite_semantic::EmbedError;

#[derive(Debug, thiserror::Error)]
pub enum SemanticFilterError {
    #[error(transparent)]
    Embedding(#[from] EmbedError),
    #[error(transparent)]
    Math(#[from] MathError),
    #[error("top_k needs to be >= 1, but was: {top_k}.")]
    TopK { top_k: usize },
    #[error("embedding model returned {returned} vectors for {expected} texts")]
    VectorCount { expected: usize, returned: usize },
}

// where the embedding ran out of context, in LiteLLM's words, since the message is part of the wire error
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FilterStage {
    Build,
    Request,
}

impl fmt::Display for FilterStage {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let text = match self {
            Self::Build => "the MCP tool descriptions during semantic router build",
            Self::Request => "the user query or the MCP tool descriptions being indexed",
        };
        formatter.write_str(text)
    }
}

#[derive(Debug, thiserror::Error)]
#[error(
    "MCP semantic tool filtering could not run: embedding model '{embedding_model}' exceeded its context window while embedding {stage}. The request was blocked instead of silently passing all tools through. Switch to an embedding model with a larger context window, or disable semantic tool filtering."
)]
pub struct ToolFilterContextWindowError {
    pub embedding_model: String,
    pub stage: FilterStage,
    pub original_error: String,
}

impl ToolFilterContextWindowError {
    #[must_use]
    pub fn new(embedding_model: &str, stage: FilterStage, original_error: String) -> Self {
        Self {
            embedding_model: embedding_model.to_owned(),
            stage,
            original_error,
        }
    }
}

// LiteLLM walks the exception tree for ContextWindowExceededError or a matching message; betterlite keeps the provider message and walks the same chain of sources.
#[must_use]
pub fn is_context_window_error(error: &SemanticFilterError) -> bool {
    let mut current: Option<&(dyn StdError + 'static)> = Some(error);
    while let Some(source) = current {
        if ExceptionCheckers::context_window(&source.to_string()) {
            return true;
        }
        current = source.source();
    }
    false
}
