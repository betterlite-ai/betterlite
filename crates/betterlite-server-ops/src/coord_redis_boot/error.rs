use std::fmt::{self, Debug, Formatter};

use betterlite_env::EnvError;
use betterlite_redis::redis_cache::error::RedisCacheError;
use betterlite_redis::redis_connection_settings::error::RedisSettingsError;
use betterlite_secret_managers::secret_lookup::error::SecretLookupError;
use thiserror::Error;

use crate::redis_cache_wiring::build::RedisCacheWiringError;
use betterlite_server_management::proxy_request_contracts::ContractError;

#[derive(Error)]
pub enum CoordRedisError {
    #[error("general_settings.coordination_redis must be a mapping of Redis connection params")]
    NotMapping,
    #[error(
        "general_settings.coordination_redis needs a connection target: set one of host, url, startup_nodes, or sentinel_nodes"
    )]
    MissingTarget,
    #[error(transparent)]
    Params(#[from] ContractError),
    #[error("the coordination Redis settings could not be read: {source}")]
    Settings {
        #[source]
        source: serde_json::Error,
    },
    #[error("REDIS_CLUSTER_NODES must be a JSON array of cluster nodes")]
    ClusterNodeType,
    #[error("REDIS_CLUSTER_NODES is not valid JSON: {source}")]
    ClusterNodes {
        #[source]
        source: serde_json::Error,
    },
    #[error("the coordination Redis params could not be read as Redis settings: {source}")]
    Overrides {
        #[source]
        source: serde_json::Error,
    },
    #[error("{}", build_diagnostic(.0))]
    Build(#[from] RedisCacheWiringError),
    #[error(transparent)]
    Secrets(#[from] SecretLookupError),
    #[error(transparent)]
    Environment(#[from] EnvError),
    #[error("{}", settings_diagnostic(.0))]
    RedisSettings(#[from] RedisSettingsError),
}

impl From<RedisCacheError> for CoordRedisError {
    fn from(error: RedisCacheError) -> Self {
        Self::Build(RedisCacheWiringError::from(error))
    }
}

// A serde type error may quote the entire manager answer, even for a non-credential field.
fn settings_diagnostic(error: &RedisSettingsError) -> String {
    match error {
        RedisSettingsError::InvalidClusterNodesJson { .. } => {
            CoordRedisError::ClusterNodeType.to_string()
        }
        RedisSettingsError::InvalidSentinelNodesJson { .. } => {
            "REDIS_SENTINEL_NODES must be a JSON array of Sentinel nodes".to_owned()
        }
        RedisSettingsError::Environment { .. }
        | RedisSettingsError::MissingTarget
        | RedisSettingsError::InvalidUrl { .. }
        | RedisSettingsError::UrlCannotStripUserinfo
        | RedisSettingsError::AwsIamRequiresTls
        | RedisSettingsError::AwsIamMissingSettings { .. }
        | RedisSettingsError::UnknownOption { .. }
        | RedisSettingsError::SecretRead { .. } => error.to_string(),
    }
}

fn build_diagnostic(error: &RedisCacheWiringError) -> String {
    if let RedisCacheWiringError::Connect(RedisCacheError::Settings(settings)) = error {
        settings_diagnostic(settings)
    } else {
        "the coordination Redis client could not be initialized".to_owned()
    }
}

impl CoordRedisError {
    pub(crate) fn client_diagnostic(&self) -> String {
        match self {
            Self::ClusterNodes { .. } => "REDIS_CLUSTER_NODES is not valid JSON".to_owned(),
            Self::ClusterNodeType
            | Self::Build(_)
            | Self::RedisSettings(_)
            | Self::NotMapping
            | Self::MissingTarget
            | Self::Environment(_) => self.to_string(),
            Self::Overrides { .. } | Self::Params(_) | Self::Settings { .. } | Self::Secrets(_) => {
                "the coordination Redis client settings are invalid".to_owned()
            }
        }
    }
}

// The typed source can contain the manager reply, so diagnostic formatting must stop at this boundary.
impl Debug for CoordRedisError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        formatter
            .debug_tuple("CoordRedisError")
            .field(&self.client_diagnostic())
            .finish()
    }
}
