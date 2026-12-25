use betterlite_config::loader::ConfigError;
use betterlite_core::api::user_router_ports::UserConfigRefusal;
use betterlite_router_ports::proxy_router::error::ProxyRouterError;
use thiserror::Error;
use tokio::task::JoinError;

use crate::health_access_and_connections::credential_scope::EnvironmentReference;

// the causes are boxed, so the refusals that carry none stay small
#[derive(Debug, Error)]
pub enum UserRouterError {
    #[error("user_config must be an object")]
    NotObject,
    #[error(transparent)]
    Environment(#[from] EnvironmentReference),
    #[error("user_config may not set {key}: a request never chooses the proxy's Redis connection")]
    Redis { key: &'static str },
    #[error("cache_responses must be a boolean")]
    CacheResponses,
    #[error("the user_config document does not encode: {0}")]
    Encode(#[source] serde_json::Error),
    #[error(transparent)]
    Load(Box<ConfigError>),
    #[error("the user router does not build: {0}")]
    Router(#[source] Box<ProxyRouterError>),
    #[error("the user router's blocking setup did not finish: {0}")]
    Join(#[source] Box<JoinError>),
    #[error("the user router's blocking setup gave no answer")]
    Unanswered,
}

// the 400s name the config's own fault; everything after the load is Router(...) raising, a 500
impl From<UserRouterError> for UserConfigRefusal {
    fn from(error: UserRouterError) -> Self {
        let message = error.to_string();
        match error {
            UserRouterError::NotObject => Self::Invalid {
                message,
                param: Some("user_config".to_owned()),
            },
            UserRouterError::Redis { key } => Self::Invalid {
                message,
                param: Some(key.to_owned()),
            },
            UserRouterError::CacheResponses => Self::Invalid {
                message,
                param: Some("cache_responses".to_owned()),
            },
            UserRouterError::Environment(_) | UserRouterError::Load(_) => Self::Invalid {
                message,
                param: None,
            },
            UserRouterError::Encode(_)
            | UserRouterError::Router(_)
            | UserRouterError::Join(_)
            | UserRouterError::Unanswered => Self::Build(message),
        }
    }
}
