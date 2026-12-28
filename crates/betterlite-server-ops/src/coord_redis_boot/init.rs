use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use betterlite_redis::breaker_metrics::BreakerMetrics;
use betterlite_redis::cache_primitives::version::{RedisVersionValue, parse_major_version};
use betterlite_redis::list_operations::{RedisListOperations, RedisListOperationsSettings};
use betterlite_redis::redis_cache::RedisCache;
use betterlite_redis::redis_cache::error::RedisCacheError;
use betterlite_redis::redis_cache_admin::{RedisAdminError, RedisCacheAdmin};
use betterlite_redis::redis_cache_values::{RedisCacheValues, RedisCacheValuesSettings};
use betterlite_redis::redis_client_factories::dispatch::build_client;
use betterlite_redis::redis_client_factories::pool::build_connection_pool;
use betterlite_redis::redis_client_reuse::breaker_gate::BreakerGate;
use betterlite_redis::redis_client_reuse::error::ClientReuseError;
use betterlite_redis::redis_client_reuse::transport::RedisTransport;
use betterlite_redis::redis_connection_settings::model::settings::{
    ClientKind, RedisConnectionSettings,
};
use betterlite_redis::redis_connection_settings::target::resolve_target;
use betterlite_redis::redis_counters::RedisCounters;
use betterlite_router::redis_failure_policy::RedisFailurePolicy;
use betterlite_router::redis_failure_policy::gate::PolicyGate;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use betterlite_secret_managers::secret_lookup::text_to_bool;
use redis::{InfoDict, Value, cmd, from_redis_value};
use secrecy::ExposeSecret as _;
use tokio::time::timeout;

use super::attach::{UsageAttach, attach_usage_redis};
use super::build::{ClientEnvironment, build_from_live_environment, build_usage_redis};
use super::env_refs::{ReferenceRead, ReferenceSource};
use super::error::CoordRedisError;
use super::settings::{
    CoordinationGeneralSettings, CoordinationLitellmSettings, CoordinationRedisBlock,
    CoordinationRedisSettings,
};
use crate::redis_cache_wiring::build::{RedisCacheRequest, RedisCacheWiring};
use betterlite_server_management::proxy_request_contracts::coordination_redis::{
    BoolOrText, CoordinationRedisParams,
};

pub(crate) const PING_TIMEOUT: Duration = Duration::from_secs(2);

#[async_trait]
pub trait UsageRedisProbe: Send + Sync {
    async fn ping(&self, redis: &RedisCache) -> Result<bool, RedisAdminError>;
}

pub struct AdminPing;

#[async_trait]
impl UsageRedisProbe for AdminPing {
    async fn ping(&self, redis: &RedisCache) -> Result<bool, RedisAdminError> {
        redis.admin.ping(None).await
    }
}

pub async fn config_coordination_params(
    settings: &CoordinationRedisSettings,
    secrets: &dyn ReferenceSource,
) -> Result<Option<CoordinationRedisParams>, CoordRedisError> {
    let Some(block) = settings.general_settings.coordination_redis.as_ref() else {
        return Ok(None);
    };
    let live = secrets.live();
    let params = block.resolve_params(&live, ReferenceRead::Secret).await?;
    if !params.has_connection_target() {
        return Err(CoordRedisError::MissingTarget);
    }
    Ok(Some(params))
}

pub async fn init_from_config(
    settings: &CoordinationRedisSettings,
    secrets: &LiveSecrets,
    wiring: &RedisCacheWiring,
    attach: &UsageAttach<'_>,
) -> Result<Option<Arc<RedisCache>>, CoordRedisError> {
    let Some(params) = config_coordination_params(settings, secrets).await? else {
        return Ok(None);
    };
    let cache = Arc::new(build_usage_redis(&params, wiring, secrets).await?);
    let enable_auth = settings.litellm_settings.enable_redis_auth_cache == Some(true);
    attach_usage_redis(&cache, enable_auth, attach);
    tracing::info!(
        "coordination_redis: using a standalone Redis from general_settings for usage tracking, rate limiting, and cross-pod coordination."
    );
    Ok(Some(cache))
}

pub async fn init_from_db(
    persisted: Option<&CoordinationRedisBlock>,
    litellm_settings: &CoordinationLitellmSettings,
    secrets: &LiveSecrets,
    wiring: &RedisCacheWiring,
    attach: &UsageAttach<'_>,
) -> Result<Option<Arc<RedisCache>>, CoordRedisError> {
    let Some(block) = persisted else {
        return Ok(None);
    };
    let params = block.resolve_params(secrets, ReferenceRead::Secret).await?;
    if !params.has_connection_target() {
        tracing::warn!(
            "coordination_redis saved in the database names no connection target; ignoring it."
        );
        return Ok(None);
    }
    let cache = Arc::new(build_usage_redis(&params, wiring, secrets).await?);
    attach_usage_redis(
        &cache,
        litellm_settings.enable_redis_auth_cache == Some(true),
        attach,
    );
    tracing::info!(
        "coordination_redis: using the standalone Redis saved in the database for usage tracking, rate limiting, and cross-pod coordination."
    );
    Ok(Some(cache))
}

// The inferred fallback never stops startup: a malformed value, an unreachable Redis and a false ping all stay in memory.
pub async fn init_env_fallback(
    litellm_settings: &CoordinationLitellmSettings,
    wiring: &RedisCacheWiring,
    secrets: &LiveSecrets,
    probe: &dyn UsageRedisProbe,
    attach: &UsageAttach<'_>,
) -> Option<Arc<RedisCache>> {
    let cache = match build_from_live_environment(wiring, secrets).await {
        Ok(Some(cache)) => Arc::new(cache),
        Ok(None) => return None,
        Err(error) => {
            let reason = error.client_diagnostic();
            tracing::warn!(
                "coordination_redis: could not build a Redis client from REDIS_* environment variables ({reason}); cross-pod coordination stays in-memory. Set general_settings.coordination_redis explicitly to require it."
            );
            return None;
        }
    };
    let reachable = match timeout(PING_TIMEOUT, probe.ping(&cache)).await {
        Ok(Ok(reachable)) => Ok(reachable),
        Ok(Err(error)) => Err(error.to_string()),
        Err(elapsed) => Err(elapsed.to_string()),
    };
    match reachable {
        Ok(true) => {}
        Ok(false) => return None,
        Err(error) => {
            tracing::warn!(
                "coordination_redis: REDIS_* environment variables named a Redis that is not reachable ({error}); cross-pod coordination stays in-memory. Set general_settings.coordination_redis explicitly to require it."
            );
            return None;
        }
    }
    let enable_auth = litellm_settings.enable_redis_auth_cache == Some(true);
    attach_usage_redis(&cache, enable_auth, attach);
    tracing::info!(
        "coordination_redis: using a standalone Redis built from REDIS_* environment variables for usage tracking, rate limiting, and cross-pod coordination."
    );
    Some(cache)
}

pub async fn buffer_redis(
    settings: &CoordinationGeneralSettings,
    usage_redis: Option<&Arc<RedisCache>>,
    wiring: &RedisCacheWiring,
    secrets: &LiveSecrets,
) -> Result<Option<Arc<RedisCache>>, CoordRedisError> {
    if let Some(redis) = usage_redis {
        return Ok(Some(Arc::clone(redis)));
    }
    if !buffer_wanted(settings.use_redis_transaction_buffer.as_ref()) {
        return Ok(None);
    }
    Ok(build_from_live_environment(wiring, secrets)
        .await?
        .map(Arc::new))
}

// litellm reads the flag as a bool or a string through str_to_bool, so "false" and "no" leave the buffer off.
fn buffer_wanted(flag: Option<&BoolOrText>) -> bool {
    match flag {
        Some(BoolOrText::Bool(value)) => *value,
        Some(BoolOrText::Text(text)) => text_to_bool(text).unwrap_or(false),
        None => false,
    }
}

// Startup nodes supplied to the constructor stay fixed for the async client.
pub(super) async fn split_cluster(
    request: RedisCacheRequest,
    wiring: &RedisCacheWiring,
    original: ClientEnvironment,
    sync: RedisConnectionSettings,
) -> Result<RedisCache, RedisCacheError> {
    let settings = original.settings;
    let target = resolve_target(
        settings.startup_nodes.as_deref(),
        settings.sentinel_nodes.as_deref(),
        settings.url.as_ref().map(ExposeSecret::expose_secret),
        settings.host.as_deref(),
    )?;
    let pool = build_connection_pool(&settings, target, &original.copy)?;
    let transport = |connection| {
        let factory = Arc::clone(&wiring.factory);
        let store = Arc::clone(&wiring.store);
        RedisTransport::new(connection, request.family, factory, store, pool.clone())
    };
    let mut clients = transport(settings)?;
    let version = cluster_version(wiring, &sync).await?;
    clients.sync_client = transport(sync)?.sync_client;
    let shared = Arc::new(clients);
    let policy = RedisFailurePolicy::new(wiring.policy, BreakerMetrics::new(None));
    let gate: Arc<dyn BreakerGate> = Arc::new(PolicyGate::new(policy, Arc::clone(&wiring.clock)));
    let hooks = Arc::clone(&wiring.hooks);
    let admin = Arc::new(RedisCacheAdmin::new(
        Arc::clone(&shared),
        request.namespace.clone(),
        Arc::clone(&hooks),
        Arc::clone(&gate),
    ));
    let counters = RedisCounters::new(shared, request.namespace, wiring.default_ttl, hooks, gate);
    let flush = request.redis_flush_size;
    let major = wiring.default_major_version;
    let cache = cluster_cache(counters, admin, flush, version, major);
    let _health = timeout(PING_TIMEOUT, cache.admin.ping(None)).await;
    Ok(cache)
}

async fn cluster_version(
    wiring: &RedisCacheWiring,
    sync: &RedisConnectionSettings,
) -> Result<RedisVersionValue, RedisCacheError> {
    // The blocking cluster handshake reads its first PING before it sets a socket timeout.
    let record = build_client(sync, ClientKind::Sync)?;
    let client = timeout(PING_TIMEOUT, wiring.factory.open_async(&record, None))
        .await
        .map_err(ClientReuseError::Timeout)??;
    let reply = timeout(PING_TIMEOUT, client.query::<Value>(&cmd("INFO"))).await;
    let _health = timeout(PING_TIMEOUT, client.query::<String>(&cmd("PING"))).await;
    let fields = match reply {
        Ok(Ok(Value::Map(nodes))) => nodes
            .into_iter()
            .find_map(|(_node, value)| from_redis_value::<InfoDict>(value).ok()),
        Ok(Ok(value)) => from_redis_value::<InfoDict>(value).ok(),
        Ok(Err(_)) | Err(_) => None,
    };
    let version = fields.and_then(|info| info.get("redis_version"));
    Ok(RedisVersionValue::Text(
        version.unwrap_or_else(|| "Unknown".to_owned()),
    ))
}

fn cluster_cache(
    counters: RedisCounters,
    admin: Arc<RedisCacheAdmin>,
    redis_flush_size: Option<usize>,
    redis_version: RedisVersionValue,
    default_major_version: u32,
) -> RedisCache {
    let transport = Arc::clone(&counters.transport);
    let hooks = Arc::clone(&counters.hooks);
    let gate = Arc::clone(&counters.gate);
    let namespace = counters.namespace.clone();
    let default_ttl = counters.default_ttl;
    let redis_major_version = parse_major_version(&redis_version, default_major_version);
    let values = RedisCacheValues::new(
        RedisCacheValuesSettings {
            namespace: namespace.clone(),
            default_ttl: Some(default_ttl),
            redis_flush_size,
        },
        Arc::clone(&transport),
        Arc::clone(&hooks),
        Arc::clone(&gate),
    );
    let lists = RedisListOperations::new(
        RedisListOperationsSettings {
            namespace: namespace.clone(),
            redis_version,
            default_major_version,
        },
        Arc::clone(&transport),
        Arc::clone(&hooks),
        Arc::clone(&gate),
    );
    RedisCache {
        namespace,
        default_ttl,
        redis_major_version,
        transport,
        hooks,
        gate,
        counters,
        admin,
        values,
        lists,
    }
}
