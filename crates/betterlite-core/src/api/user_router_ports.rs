use std::sync::Arc;

use async_trait::async_trait;
use betterlite_models::decisions::Json;
use thiserror::Error;

// core names neither the server nor the SDK, so the builder's refusals reach a route as text with LiteLLM's status
#[derive(Clone, Debug, Error, PartialEq, Eq)]
pub enum UserConfigRefusal {
    #[error("{message}")]
    Invalid {
        message: String,
        param: Option<String>,
    },
    // Router(...) raising inside route_request, which the proxy answers with a 500
    #[error("{0}")]
    Build(String),
}

impl UserConfigRefusal {
    #[must_use]
    pub const fn status(&self) -> u16 {
        match self {
            Self::Invalid { .. } => 400,
            Self::Build(_) => 500,
        }
    }
}

// _route_user_config_request's Router(**filtered), handed to a route family as its own router port
#[async_trait]
pub trait UserRouterPorts<Port>: Send + Sync
where
    Port: ?Sized + Send + Sync,
{
    async fn for_config(&self, user_config: Json) -> Result<Arc<Port>, UserConfigRefusal>;
}
