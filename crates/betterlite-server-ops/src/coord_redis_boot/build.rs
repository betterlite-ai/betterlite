use std::collections::BTreeMap;

use betterlite_config::sections::settings::JsonValue;
use betterlite_redis::redis_cache::RedisCache;
use betterlite_redis::redis_cache::error::RedisCacheError;
use betterlite_redis::redis_client_reuse::transport::RedisCacheFamily;
use betterlite_redis::redis_connection_settings::environment::EnvironmentLookup;
use betterlite_redis::redis_connection_settings::error::RedisSettingsError;
use betterlite_redis::redis_connection_settings::model::scalars::FloatOrText;
use betterlite_redis::redis_connection_settings::model::settings::{ClientKind, RedisOverrides};
use betterlite_redis::redis_connection_settings::resolve::resolve_redis_kwargs;
use betterlite_redis::redis_connection_settings::secret_reads::read_through_manager;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use betterlite_secret_managers::secret_lookup::text_to_bool;
use secrecy::ExposeSecret as _;
use serde::de::Error as _;

use super::error::CoordRedisError;
use crate::redis_cache_wiring::build::{
    RedisCacheRequest, RedisCacheWiring, RedisCacheWiringError,
};
use betterlite_server_management::proxy_request_contracts::coordination_redis::CoordinationRedisParams;

pub const REDIS_CLUSTER_NODES: &str = "REDIS_CLUSTER_NODES";
const REDIS_SENTINEL_NODES: &str = "REDIS_SENTINEL_NODES";
const REDIS_SOCKET_TIMEOUT: &str = "REDIS_SOCKET_TIMEOUT";
const CACHE_TIMEOUT: FloatOrText = FloatOrText::Value(5.0_f64);

// litellm only branches on cluster mode for a non-empty node list; an empty or absent REDIS_CLUSTER_NODES keeps the plain client.
pub fn usage_family<E>(
    params: &CoordinationRedisParams,
    env: &E,
) -> Result<RedisCacheFamily, CoordRedisError>
where
    E: EnvironmentLookup + ?Sized,
{
    match explicit_family(params) {
        Some(family) => Ok(family),
        None => env_family(env),
    }
}

fn explicit_family(params: &CoordinationRedisParams) -> Option<RedisCacheFamily> {
    match params.startup_nodes.as_deref() {
        Some([]) => Some(RedisCacheFamily::Standalone),
        Some(_) => Some(RedisCacheFamily::Cluster),
        None => None,
    }
}

pub fn env_family<E>(env: &E) -> Result<RedisCacheFamily, CoordRedisError>
where
    E: EnvironmentLookup + ?Sized,
{
    let Some(text) = node_list(env, REDIS_CLUSTER_NODES) else {
        return Ok(RedisCacheFamily::Standalone);
    };
    cluster_family(&text)
}

fn cluster_family(text: &str) -> Result<RedisCacheFamily, CoordRedisError> {
    let parsed: JsonValue =
        serde_json::from_str(text).map_err(|source| CoordRedisError::ClusterNodes { source })?;
    Ok(if selects_cluster(&parsed) {
        RedisCacheFamily::Cluster
    } else {
        RedisCacheFamily::Standalone
    })
}

#[must_use]
pub fn env_has_redis_target<E>(env: &E) -> bool
where
    E: EnvironmentLookup + ?Sized,
{
    env.lookup("REDIS_HOST").is_some()
        || env.lookup("REDIS_URL").is_some()
        || node_list(env, REDIS_CLUSTER_NODES).is_some()
        || node_list(env, REDIS_SENTINEL_NODES).is_some()
}

// get_secret_str turns the exact "true"/"false" texts into bools and then answers None, so such a value names no node list.
fn node_list<E>(env: &E, name: &str) -> Option<String>
where
    E: EnvironmentLookup + ?Sized,
{
    env.lookup(name)
        .filter(|text| text_to_bool(text.as_str()).is_none())
}

pub async fn usage_reads(
    params: &CoordinationRedisParams,
    secrets: &LiveSecrets,
) -> Result<(BTreeMap<String, String>, RedisCacheFamily), CoordRedisError> {
    // The proxy selects a cache class before RedisCache reads any client kwargs.
    let family = if let Some(configured) = explicit_family(params) {
        configured
    } else {
        let nodes = secrets
            .secret_str(REDIS_CLUSTER_NODES)
            .await
            .map_err(|source| RedisSettingsError::SecretRead {
                name: REDIS_CLUSTER_NODES.to_owned(),
                source,
            })?;
        match nodes {
            Some(text) => cluster_family(text.expose_secret())?,
            None => RedisCacheFamily::Standalone,
        }
    };
    let request = usage_cache_request(params, family)?;
    let (environment, resolved) = read_through_manager(secrets, |probe| {
        replay_client(request.overrides.clone(), probe)
    })
    .await?;
    resolved?;
    Ok((environment, family))
}

fn replay_client<E>(overrides: RedisOverrides, env: &E) -> Result<(), RedisCacheWiringError>
where
    E: EnvironmentLookup,
{
    resolve_redis_kwargs(overrides, ClientKind::Async, env)
        .map(drop)
        .map_err(RedisCacheError::from)
        .map_err(RedisCacheWiringError::from)
}

pub async fn build_usage_redis(
    params: &CoordinationRedisParams,
    wiring: &RedisCacheWiring,
    secrets: &LiveSecrets,
) -> Result<RedisCache, CoordRedisError> {
    let (environment, family) = usage_reads(params, secrets).await?;
    let request = usage_cache_request(params, family)?;
    wiring
        .build(request, &environment)
        .await
        .map_err(CoordRedisError::from)
}

pub async fn build_from_env(
    wiring: &RedisCacheWiring,
    env: &BTreeMap<String, String>,
) -> Result<Option<RedisCache>, CoordRedisError> {
    let Some(request) = environment_request(env)? else {
        return Ok(None);
    };
    let cache = wiring.build(request, env).await?;
    Ok(Some(cache))
}

// proxy_server.py asks get_secret for the target names and stops there when none is set, so the replay checks presence before it resolves
pub async fn build_from_live_environment(
    wiring: &RedisCacheWiring,
    secrets: &LiveSecrets,
) -> Result<Option<RedisCache>, CoordRedisError> {
    let (environment, replayed) = read_through_manager(secrets, |probe| {
        let request = environment_request(probe)?;
        if let Some(client) = &request {
            replay_client(client.overrides.clone(), probe)?;
        }
        Ok::<_, CoordRedisError>(request)
    })
    .await?;
    let Some(client) = replayed? else {
        return Ok(None);
    };
    Ok(Some(wiring.build(client, &environment).await?))
}

// litellm passes every REDIS_* connection value as an explicit kwarg, so a configured socket timeout reaches the client instead of the cache's five second default.
fn environment_request<E>(env: &E) -> Result<Option<RedisCacheRequest>, CoordRedisError>
where
    E: EnvironmentLookup + ?Sized,
{
    if !env_has_redis_target(env) {
        return Ok(None);
    }
    let family = env_family(env)?;
    let mut overrides = RedisOverrides::default();
    overrides.socket_timeout.get_or_insert_with(|| {
        env.lookup(REDIS_SOCKET_TIMEOUT)
            .filter(|text| !text.trim().is_empty())
            .map_or(CACHE_TIMEOUT, FloatOrText::Text)
    });
    Ok(Some(RedisCacheRequest {
        overrides,
        family,
        namespace: None,
        redis_flush_size: None,
    }))
}

// litellm hands RedisCache every model_dump field, so the cache's own namespace and flush size come from the block and the client never sees them.
fn usage_cache_request(
    params: &CoordinationRedisParams,
    family: RedisCacheFamily,
) -> Result<RedisCacheRequest, CoordRedisError> {
    let mut carried = params.clone();
    carried.password = None;
    carried.url = None;
    carried.sentinel_password = None;
    let serialized =
        serde_json::to_value(&carried).map_err(|source| CoordRedisError::Overrides { source })?;
    let JsonValue::Object(fields) = serialized else {
        return Err(CoordRedisError::Overrides {
            source: serde_json::Error::custom("the coordination Redis params are not an object"),
        });
    };
    let settings = fields
        .into_iter()
        .filter(|(name, value)| {
            !value.is_null() && name != "namespace" && name != "redis_flush_size"
        })
        .collect();
    let mut overrides = serde_json::from_value::<RedisOverrides>(JsonValue::Object(settings))
        .map_err(|source| CoordRedisError::Overrides { source })?;
    overrides.socket_timeout.get_or_insert(CACHE_TIMEOUT);
    overrides.password = params.password.clone().map(Some);
    overrides.url = params.url.clone().map(Some);
    overrides
        .sentinel_password
        .clone_from(&params.sentinel_password);
    Ok(RedisCacheRequest {
        overrides,
        family,
        namespace: params
            .extra
            .get("namespace")
            .and_then(JsonValue::as_str)
            .map(str::to_owned),
        redis_flush_size: params
            .extra
            .get("redis_flush_size")
            .and_then(JsonValue::as_u64)
            .and_then(|size| usize::try_from(size).ok()),
    })
}

// An empty, zero, false or null JSON value in REDIS_CLUSTER_NODES names no nodes, so it selects the plain client.
fn selects_cluster(value: &JsonValue) -> bool {
    match value {
        JsonValue::Null => false,
        JsonValue::Bool(flag) => *flag,
        JsonValue::Number(number) => number
            .as_f64()
            .is_none_or(|number_value| number_value != 0.0_f64),
        JsonValue::String(text) => !text.is_empty(),
        JsonValue::Array(items) => !items.is_empty(),
        JsonValue::Object(fields) => !fields.is_empty(),
    }
}
