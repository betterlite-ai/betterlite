use betterlite_error::error::ErrorClass;
use thiserror::Error;

use crate::adaptive_selection::error::AdaptiveSelectionError;
use crate::deployment_catalog::error::CatalogLookupError;
use crate::quality_router::error::QualityRouterError;

#[derive(Debug, Error)]
pub enum HookError {
    #[error(transparent)]
    Lookup(#[from] CatalogLookupError),
    // the LiteLLM exception a port raised: the compaction arm, member access, a plugin or a provider-calling strategy
    #[error("the pre-routing hook raised {class:?}")]
    Raised { class: ErrorClass },
    #[error(transparent)]
    Quality(#[from] QualityRouterError),
    #[error(transparent)]
    Adaptive(#[from] AdaptiveSelectionError),
    #[error("the routing decision does not convert to its logged shape: {0}")]
    Decision(#[from] serde_json::Error),
}

impl From<ErrorClass> for HookError {
    fn from(class: ErrorClass) -> Self {
        Self::Raised { class }
    }
}
