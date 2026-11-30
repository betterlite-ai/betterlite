use std::collections::BTreeMap;
use std::error::Error as StdError;

use betterlite_cache::configuration::backend_construction::BackendConstructionError;
use betterlite_cache::configuration::settings::CacheSettings;
use betterlite_cache::configuration::settings::DEFAULT_REDIS_MAJOR_VERSION;
use betterlite_cache::configuration::settings::DEFAULT_REDIS_TTL_SECONDS;
use betterlite_cache::types::cache_type::CacheMode;
use betterlite_cache::types::cache_type::LiteLlmCacheType;
use betterlite_cache::types::call_type::SUPPORTED_CALL_TYPES;
use betterlite_cache::types::semantic::SemanticCacheScope;
use serde_json::{Map, Value};
use thiserror::Error;

use crate::shared_ports::cache::params::redis_overrides;

// The serde error quotes the offending value, so the message names only the option's path and the source stays unformatted.
#[derive(Debug, Error)]
pub(super) enum ConnectionTestError {
    #[error("the redis option \"{}\" has the wrong type or value", .source.path())]
    Options {
        #[source]
        source: serde_path_to_error::Error<serde_json::Error>,
    },
    #[error("the cache could not be constructed")]
    Construction(#[source] BackendConstructionError),
    #[error("the temporary cache is not a redis cache")]
    NotRedis,
}

// Python binds Cache's named options and hands the rest to redis-py as keyword arguments; the shared split does the same.
pub(super) fn cache_settings_from_map(
    settings: &Map<String, Value>,
) -> Result<CacheSettings, ConnectionTestError> {
    let options: BTreeMap<String, Value> = settings.clone().into_iter().collect();
    let redis =
        redis_overrides(options).map_err(|source| ConnectionTestError::Options { source })?;
    Ok(CacheSettings {
        cache_type: LiteLlmCacheType::Redis,
        mode: CacheMode::DefaultOn,
        namespace: None,
        ttl: None,
        default_in_memory_ttl: None,
        default_in_redis_ttl: None,
        supported_call_types: SUPPORTED_CALL_TYPES.to_vec(),
        semantic_cache_scope: SemanticCacheScope::Key,
        redis,
        redis_flush_size: None,
        redis_default_ttl: DEFAULT_REDIS_TTL_SECONDS,
        redis_default_major_version: DEFAULT_REDIS_MAJOR_VERSION,
        disk_cache_dir: None,
        backend: None,
    })
}

// LiteLLM reports the exception raised inside the cache; the outermost betterlite error only says the cache could not be created.
pub(super) fn deepest_source(source: &(dyn StdError + 'static)) -> String {
    let mut text = source.to_string();
    let mut cause = source.source();
    while let Some(inner) = cause {
        text = inner.to_string();
        cause = inner.source();
    }
    text
}
