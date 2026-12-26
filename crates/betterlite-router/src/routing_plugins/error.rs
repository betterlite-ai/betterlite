use thiserror::Error;

use crate::complexity_placement::error::TierPlacementError;

// what a plugin adapter reports instead of a reply; Python's exception text stays out of it
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum PluginCallError {
    #[error("the plugin did not answer within its deadline")]
    TimedOut,
    #[error("the plugin call was cancelled")]
    Cancelled,
    #[error("the plugin raised {class}")]
    Raised { class: String },
    #[error("the plugin could not be called")]
    Unavailable,
}

#[derive(Debug, Error)]
pub enum RoutingPluginError {
    #[error("routing plugin {index} failed")]
    Plugin {
        index: usize,
        #[source]
        source: PluginCallError,
    },
    #[error("a routing plugin reply of {size} bytes exceeds the {limit} byte limit")]
    ReplyTooLarge { size: usize, limit: usize },
    #[error("a routing plugin reply is not a RoutingContext")]
    Reply {
        #[source]
        source: serde_json::Error,
    },
    #[error("No models configured for tier {tier}")]
    NoModelsForTier { tier: String },
    #[error("No candidate models left for tier {tier} after routing-plugin filtering")]
    NoCandidatesLeft { tier: String },
    #[error(transparent)]
    Pick(#[from] TierPlacementError),
}
