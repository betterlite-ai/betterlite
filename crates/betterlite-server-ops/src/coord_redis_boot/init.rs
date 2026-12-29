use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use betterlite_redis::breaker_metrics::BreakerMetrics;
use betterlite_redis::cache_primitives::{
    protocol::AsyncRedisCommands as _,
    version::{RedisVersionValue, parse_major_version},
};
use betterlite_redis::list_operations::{RedisListOperations, RedisListOperationsSettings};
use betterlite_redis::redis_cache::RedisCache;
use betterlite_redis::redis_cache_admin::health::ping_commands;
use betterlite_redis::redis_cache_admin::{RedisAdminError, RedisCacheAdmin};
use betterlite_redis::redis_cache_values::{RedisCacheValues, RedisCacheValuesSettings};
use betterlite_redis::redis_client_factories::RedisClient;
use betterlite_redis::redis_client_reuse::cache_key::async_client_cache_key;
use betterlite_redis::redis_client_reuse::{
    breaker_gate::BreakerGate, service_event::ServiceEvent, transport::RedisTransport,
};
use betterlite_redis::redis_counters::RedisCounters;
use betterlite_redis::redis_live_client::LiveAsyncClient;
use betterlite_router::redis_failure_policy::{RedisFailurePolicy, gate::PolicyGate};
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use betterlite_secret_managers::secret_lookup::text_to_bool;
use redis::{InfoDict, Value, cmd, from_redis_value};
use tokio::time::timeout;

use super::attach::{UsageAttach, attach_usage_redis};
use super::build::{build_from_live_environment, build_usage_redis};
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

pub(super) async fn server_version(
    wiring: &RedisCacheWiring,
    record: &RedisClient,
    discovery: Option<LiveAsyncClient>,
) -> RedisVersionValue {
    let client = match discovery {
        Some(connected) => Some(connected),
        None => wiring.factory.open_async(record, None).await.ok(),
    };
    let reply = match client {
        Some(opened) => opened.query::<Value>(&cmd("INFO")).await.ok(),
        None => None,
    };
    let info = match reply {
        Some(Value::Map(nodes)) => nodes
            .into_iter()
            .find_map(|(_node, value)| from_redis_value::<InfoDict>(value).ok()),
        Some(value) => from_redis_value::<InfoDict>(value).ok(),
        None => None,
    };
    let version = info.and_then(|fields| fields.get("redis_version"));
    RedisVersionValue::Text(version.unwrap_or_else(|| "Unknown".to_owned()))
}

async fn split_health(wiring: &RedisCacheWiring, sync: &RedisClient, clients: &RedisTransport) {
    let failure = |call_type| {
        let event = ServiceEvent {
            call_type,
            duration: Duration::ZERO,
            key: None,
        };
        let error = RedisAdminError::StartupConnection;
        tracing::error!(error = %error, call_type, "Error connecting to Redis client");
        wiring.hooks.failure(&event, &error);
    };
    match wiring.factory.open_async(sync, None).await {
        Ok(client) if client.ping().await.is_ok() => {}
        Ok(_) | Err(_) => failure("redis_sync_ping"),
    }
    let pool = clients.pool.as_ref();
    match wiring.factory.open_async(&clients.async_record, pool).await {
        Ok(client) => {
            let _health = ping_commands(&client, wiring.hooks.as_ref(), None).await;
        }
        Err(_source) => failure("async_ping"),
    }
}

fn assemble(
    clients: RedisTransport,
    request: RedisCacheRequest,
    wiring: &RedisCacheWiring,
    redis_version: RedisVersionValue,
) -> RedisCache {
    let transport = Arc::new(clients);
    let policy = RedisFailurePolicy::new(wiring.policy, BreakerMetrics::new(None));
    let gate: Arc<dyn BreakerGate> = Arc::new(PolicyGate::new(policy, Arc::clone(&wiring.clock)));
    let hooks = Arc::clone(&wiring.hooks);
    let namespace = request.namespace;
    let default_ttl = wiring.default_ttl;
    let default_major_version = wiring.default_major_version;
    let redis_major_version = parse_major_version(&redis_version, default_major_version);
    let client = || Arc::clone(&transport);
    let events = || Arc::clone(&hooks);
    let breaker = || Arc::clone(&gate);
    let name = || namespace.clone();
    let admin = RedisCacheAdmin::new(client(), name(), events(), breaker());
    let counters = RedisCounters::new(client(), name(), default_ttl, events(), breaker());
    let value_options = RedisCacheValuesSettings {
        namespace: name(),
        default_ttl: Some(default_ttl),
        redis_flush_size: request.redis_flush_size,
    };
    let values = RedisCacheValues::new(value_options, client(), events(), breaker());
    let list_options = RedisListOperationsSettings {
        namespace: name(),
        redis_version,
        default_major_version,
    };
    let lists = RedisListOperations::new(list_options, client(), events(), breaker());
    RedisCache {
        transport,
        values,
        counters,
        admin: Arc::new(admin),
        lists,
        namespace,
        default_ttl,
        redis_major_version,
        hooks,
        gate,
    }
}

pub(super) async fn finish(
    mut transport: RedisTransport,
    request: RedisCacheRequest,
    wiring: &RedisCacheWiring,
    record: &RedisClient,
    version: RedisVersionValue,
) -> RedisCache {
    let key = async_client_cache_key(&transport.settings);
    let same = key == transport.cache_key;
    transport.cache_key = key;
    let cache = assemble(transport, request, wiring, version);
    // Both shared probes open the async record, so rotated targets need separate sockets.
    if same {
        Box::pin(cache.admin.setup_health_pings()).await;
    } else {
        split_health(wiring, record, &cache.transport).await;
    }
    cache
}
