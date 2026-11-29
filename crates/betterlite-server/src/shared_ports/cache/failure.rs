use betterlite_cache::backend::BackendError;
use betterlite_cache::configuration::backend_construction::BackendConstructionError;
use betterlite_redis::redis_cache::error::RedisCacheError;
use betterlite_redis::redis_connection_settings::error::RedisSettingsError;

use crate::cache_settings_update::manager::CacheReinitError;
use crate::coord_redis_boot::error::CoordRedisError;
use crate::redis_cache_wiring::build::RedisCacheWiringError;

// a sync init inside a runtime still runs on a worker, and B4299 opens its backend through tokio
pub(super) const fn runtime_missing() -> CacheReinitError {
    CacheReinitError::Init {
        source: BackendConstructionError::Memory {
            source: BackendError::Unsupported("initialise a cache outside a Tokio runtime"),
        },
    }
}

pub(super) const fn wiring_failure(source: RedisCacheWiringError) -> CacheReinitError {
    match source {
        RedisCacheWiringError::Connect(source) => CacheReinitError::Init {
            source: BackendConstructionError::Redis { source },
        },
    }
}

// build_from_env reports the same redis settings and client failures a plain Redis backend does
pub(super) fn build_failure(source: CoordRedisError) -> CacheReinitError {
    let redis = match source {
        CoordRedisError::ClusterNodes { source } => {
            RedisCacheError::Settings(RedisSettingsError::InvalidClusterNodesJson { source })
        }
        CoordRedisError::Build(RedisCacheWiringError::Connect(source)) => source,
        other @ (CoordRedisError::NotMapping
        | CoordRedisError::MissingTarget
        | CoordRedisError::Params(_)
        | CoordRedisError::Settings { .. }
        | CoordRedisError::Overrides { .. }
        | CoordRedisError::Secrets(_)
        | CoordRedisError::LookupTask { .. }
        | CoordRedisError::LookupMissing
        | CoordRedisError::Environment(_)) => {
            RedisCacheError::Settings(RedisSettingsError::UnknownOption {
                name: other.to_string(),
            })
        }
    };
    CacheReinitError::Init {
        source: BackendConstructionError::Redis { source: redis },
    }
}
