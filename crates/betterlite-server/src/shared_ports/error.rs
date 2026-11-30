use betterlite_cache::configuration::backend_construction::BackendConstructionError;
use betterlite_db::postgres_store::errors::DbError;
use betterlite_redis::redis_cache::error::RedisCacheError;
use betterlite_redis::redis_connection_settings::error::RedisSettingsError;
use thiserror::Error;

use crate::agent_rows::codec::RowDecodeError;
use crate::cache_settings_update::manager::CacheReinitError;

// a stored cache row LiteLLM would hand to Cache(**params) and pydantic or redis-py would refuse
#[derive(Debug, Error)]
pub(crate) enum CacheParamError {
    #[error("the cache option \"{}\" has the wrong type or value", .source.path())]
    Option {
        #[source]
        source: serde_path_to_error::Error<serde_json::Error>,
    },
    #[error("the cache option \"{name}\" is out of range")]
    OutOfRange { name: &'static str },
}

// CacheReinitError names only a backend construction failure, so a refused option is reported as the redis client's unknown option
impl From<CacheParamError> for CacheReinitError {
    fn from(error: CacheParamError) -> Self {
        let name = match &error {
            CacheParamError::Option { source } => source.path().to_string(),
            CacheParamError::OutOfRange { name } => (*name).to_owned(),
        };
        Self::Init {
            source: BackendConstructionError::Redis {
                source: RedisCacheError::Settings(RedisSettingsError::UnknownOption { name }),
            },
        }
    }
}

// reading or registering the one agent row a read-through found
#[derive(Debug, Error)]
pub(crate) enum AgentSyncError {
    #[error("the agent row could not be read: {source}")]
    Database {
        #[source]
        source: DbError,
    },
    #[error("the agent row could not be decoded: {source}")]
    Decode {
        #[source]
        source: RowDecodeError,
    },
    #[error("the agent row could not be converted to the registry type: {source}")]
    Convert {
        #[source]
        source: serde_json::Error,
    },
}
