use betterlite_cache::backend::BackendError;
use betterlite_cache::configuration::backend_construction::BackendConstructionError;
use betterlite_redis::redis_cache::error::RedisCacheError;
use betterlite_redis::redis_connection_settings::error::RedisSettingsError;
use betterlite_server_ops::semantic_cache::SemanticBuildError;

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

// a REDIS_* name the manager could not answer fails the cache the way a malformed option does
pub(super) const fn settings_failure(source: RedisSettingsError) -> CacheReinitError {
    CacheReinitError::Init {
        source: BackendConstructionError::Redis {
            source: RedisCacheError::Settings(source),
        },
    }
}

pub(super) fn wiring_failure(error: RedisCacheWiringError) -> CacheReinitError {
    match error {
        RedisCacheWiringError::Connect(source) => CacheReinitError::Init {
            source: BackendConstructionError::Redis { source },
        },
    }
}

// build_from_env reports the same redis settings and client failures a plain Redis backend does
pub(super) fn build_failure(error: CoordRedisError) -> CacheReinitError {
    let redis = match error {
        CoordRedisError::ClusterNodes { source } => {
            RedisCacheError::Settings(RedisSettingsError::InvalidClusterNodesJson { source })
        }
        CoordRedisError::Build(RedisCacheWiringError::Connect(source)) => source,
        CoordRedisError::RedisSettings(source) => RedisCacheError::Settings(source),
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

// CacheReinitError has only B4299 construction errors. Follow the stored-option path for rejected semantic settings.
pub(super) fn cache_failure(error: SemanticBuildError) -> CacheReinitError {
    match error {
        SemanticBuildError::Cache(source) => CacheReinitError::Init { source },
        other @ (SemanticBuildError::Redis(_)
        | SemanticBuildError::Valkey(_)
        | SemanticBuildError::Qdrant(_)
        | SemanticBuildError::Environment(_)
        | SemanticBuildError::Invalid { .. }) => {
            settings_failure(RedisSettingsError::UnknownOption {
                name: other.to_string(),
            })
        }
    }
}
