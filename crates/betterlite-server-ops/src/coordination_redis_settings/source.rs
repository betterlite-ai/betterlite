#[cfg(any(test, feature = "testing"))]
use std::collections::BTreeMap;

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

// litellm's _coordination_redis_source: an explicit block, then the response cache's plain Redis client, then REDIS_*.
fn configured_source(
    settings: Option<&JsonValue>,
    cache_backend: CacheBackendKind,
) -> Option<CoordinationRedisSource> {
    if settings.is_some_and(carries_value) {
        return Some(CoordinationRedisSource::CoordinationRedis);
    }
    if cache_backend == CacheBackendKind::Redis {
        return Some(CoordinationRedisSource::CacheBackend);
    }
    None
}

#[cfg(any(test, feature = "testing"))]
#[must_use]
pub fn coordination_redis_source(
    settings: Option<&JsonValue>,
    cache_backend: CacheBackendKind,
    environment: &BTreeMap<String, String>,
) -> Option<CoordinationRedisSource> {
    configured_source(settings, cache_backend).or_else(|| {
        env_has_redis_target(environment).then_some(CoordinationRedisSource::Environment)
    })
}

pub async fn live_source(
    settings: Option<&JsonValue>,
    cache_backend: CacheBackendKind,
    secrets: &LiveSecrets,
) -> Result<Option<CoordinationRedisSource>, RedisSettingsError> {
    if let Some(source) = configured_source(settings, cache_backend) {
        return Ok(Some(source));
    }
    let (_copy, present) =
        read_through_manager(secrets, |probe| env_has_redis_target(probe)).await?;
    Ok(present.then_some(CoordinationRedisSource::Environment))
}

impl CoordinationRedisSource {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::CoordinationRedis => "coordination_redis",
            Self::CacheBackend => "cache_backend",
            Self::Environment => "environment",
        }
    }
}
