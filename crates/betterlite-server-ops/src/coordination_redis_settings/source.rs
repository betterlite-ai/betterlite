use betterlite_config::sections::settings::JsonValue;
use betterlite_redis::redis_connection_settings::error::RedisSettingsError;
use betterlite_redis::redis_connection_settings::secret_reads::read_through_manager;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use serde::Serialize;

use crate::cache_settings_read::view::carries_value;
use crate::coord_redis_boot::build::env_has_redis_target;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CoordinationRedisSource {
    CoordinationRedis,
    CacheBackend,
    Environment,
}

// litellm tests the response cache against RedisCache and RedisClusterCache; the caller maps its own backend here.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CacheBackendKind {
    Redis,
    Other,
}

// litellm's _coordination_redis_source: an explicit block, then the response cache's plain Redis client, then REDIS_* through get_secret.
pub async fn coordination_redis_source(
    settings: Option<&JsonValue>,
    cache_backend: CacheBackendKind,
    secrets: &LiveSecrets,
) -> Result<Option<CoordinationRedisSource>, RedisSettingsError> {
    if settings.is_some_and(carries_value) {
        return Ok(Some(CoordinationRedisSource::CoordinationRedis));
    }
    if cache_backend == CacheBackendKind::Redis {
        return Ok(Some(CoordinationRedisSource::CacheBackend));
    }
    let (_read, has_target) =
        read_through_manager(secrets, |probe| env_has_redis_target(probe)).await?;
    Ok(has_target.then_some(CoordinationRedisSource::Environment))
}
