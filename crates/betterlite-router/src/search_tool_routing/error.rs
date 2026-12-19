use thiserror::Error;

use crate::fallback_attempts::error::FallbackError;

// SearchAPIRouter's ValueErrors, with the texts LiteLLM raises them with
#[derive(Debug, Error)]
pub enum SearchToolRoutingError {
    #[error("Search tool '{name}' not found in router.search_tools")]
    NotFound { name: String },
    #[error("search_tool_name or model parameter is required for search")]
    NameRequired,
    #[error("search_provider not found in litellm_params for search tool '{name}'")]
    ProviderMissing { name: String },
}

// What one search call fails with: the routing steps before the engine keep their own type
#[derive(Debug, Error)]
pub enum SearchRunError {
    #[error(transparent)]
    Selection(#[from] SearchToolRoutingError),
    #[error(transparent)]
    Fallback(#[from] FallbackError),
}
