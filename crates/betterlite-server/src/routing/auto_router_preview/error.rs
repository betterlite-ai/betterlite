use betterlite_config::loader::ConfigError;
use betterlite_router::complexity_pipeline::PipelineError;
use betterlite_router::complexity_turn_overrides::semantic::SemanticError;
use betterlite_router::strategy_registration::error::RegistrationError;
use betterlite_semantic::EmbedError;
use tokio::task::JoinError;

use crate::app::inference::router_completion::RouterPortError;

#[derive(Debug, thiserror::Error)]
pub enum PreviewRouteError {
    #[error("the proxy's strategy registration has not started")]
    NoStrategies,
    #[error("the proxy has no router installed")]
    NoRouter,
    #[error("the routing test config does not encode: {0}")]
    Encode(#[from] serde_json::Error),
    #[error("the routing test config load stopped: {0}")]
    Load(#[from] JoinError),
    #[error(transparent)]
    Config(#[from] ConfigError),
    #[error("the routing test config declares no complexity router")]
    NoMarker,
    // B021's server half builds the cached-model chooser; until then a preview cannot reproduce the warm-cache swap
    #[error("cache_aware_routing has no cached-model chooser on this proxy yet")]
    CacheAware,
    #[error(transparent)]
    Registration(#[from] RegistrationError),
    #[error(transparent)]
    Ports(#[from] RouterPortError),
    #[error("the affinity claim caches cannot be built")]
    Claims,
    #[error(transparent)]
    Semantic(#[from] SemanticError<EmbedError>),
    #[error(transparent)]
    Pipeline(#[from] PipelineError),
}
