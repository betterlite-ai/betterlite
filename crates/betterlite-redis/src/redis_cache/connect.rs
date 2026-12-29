use std::io;
use std::sync::Arc;

use redis::{RedisError, cmd};
use secrecy::ExposeSecret;
use tokio::time::timeout;

use super::RedisCache;
use super::error::RedisCacheError;
use crate::cache_primitives::version::{RedisVersionValue, parse_major_version};
use crate::list_operations::{RedisListOperations, RedisListOperationsSettings};
use crate::redis_cache_admin::info_parse::InfoValue;
use crate::redis_cache_admin::{RedisAdminError, RedisCacheAdmin};
use crate::redis_cache_values::{RedisCacheValues, RedisCacheValuesSettings};
use crate::redis_client_factories::RedisClient;
use crate::redis_client_factories::pool::build_connection_pool;
use crate::redis_client_reuse::breaker_gate::BreakerGate;
use crate::redis_client_reuse::error::ClientReuseError;
use crate::redis_client_reuse::service_hooks::ServiceHooks;
use crate::redis_client_reuse::store::RedisClientStore;
use crate::redis_client_reuse::transport::{RedisCacheFamily, RedisTransport};
use crate::redis_connection_settings::environment::EnvironmentLookup;
use crate::redis_connection_settings::model::scalars::Scalar;
use crate::redis_connection_settings::model::settings::{ClientKind, RedisOverrides};
use crate::redis_connection_settings::resolve::resolve_redis_kwargs;
use crate::redis_connection_settings::target::resolve_target;
use crate::redis_counters::RedisCounters;
use crate::redis_live_client::connection_info::timeouts;
use crate::redis_live_client::{LiveAsyncClient, LiveClientError, LiveClientFactory};

// litellm's RedisCache.__init__ defaults socket_timeout to 5.0 seconds
const SOCKET_TIMEOUT_SECONDS: f64 = 5.0;
const UNKNOWN_VERSION: &str = "Unknown";

pub struct RedisCacheOptions {
    pub overrides: RedisOverrides,
    pub family: RedisCacheFamily,
    pub namespace: Option<String>,
    pub default_ttl: i64,
    pub redis_flush_size: Option<usize>,
    pub default_major_version: u32,
    pub factory: Arc<LiveClientFactory>,
    pub store: Arc<RedisClientStore>,
    pub hooks: Arc<dyn ServiceHooks>,
    pub gate: Arc<dyn BreakerGate>,
}

pub async fn connect<E>(options: RedisCacheOptions, env: &E) -> Result<RedisCache, RedisCacheError>
where
    E: EnvironmentLookup + Sync,
{
    let transport = resolve_transport(&options, env)?;
    let (values, counters, admin) = build_slices(&transport, &options);
    let version = Box::pin(read_version(&transport)).await?;
    let redis_major_version = parse_major_version(&version, options.default_major_version);
    let lists = RedisListOperations::new(
        RedisListOperationsSettings {
            namespace: options.namespace.clone(),
            redis_version: version,
            default_major_version: options.default_major_version,
        },
        Arc::clone(&transport),
        Arc::clone(&options.hooks),
        Arc::clone(&options.gate),
    );
    Box::pin(admin.setup_health_pings()).await;
    Ok(RedisCache {
        transport,
        values,
        counters,
        admin,
        lists,
        namespace: options.namespace,
        default_ttl: options.default_ttl,
        redis_major_version,
        hooks: options.hooks,
        gate: options.gate,
    })
}

fn resolve_transport<E>(
    options: &RedisCacheOptions,
    env: &E,
) -> Result<Arc<RedisTransport>, RedisCacheError>
where
    E: EnvironmentLookup,
{
    let overrides = with_default_socket_timeout(options.overrides.clone());
    let settings = resolve_redis_kwargs(overrides, ClientKind::Async, env)?;
    let target = resolve_target(
        settings.startup_nodes.as_deref(),
        settings.sentinel_nodes.as_deref(),
        settings.url.as_ref().map(ExposeSecret::expose_secret),
        settings.host.as_deref(),
    )?;
    let pool = build_connection_pool(&settings, target, env)?;
    let transport = RedisTransport::new(
        settings,
        options.family,
        Arc::clone(&options.factory),
        Arc::clone(&options.store),
        pool,
    )?;
    Ok(Arc::new(transport))
}

fn build_slices(
    transport: &Arc<RedisTransport>,
    options: &RedisCacheOptions,
) -> (RedisCacheValues, RedisCounters, Arc<RedisCacheAdmin>) {
    let values = RedisCacheValues::new(
        RedisCacheValuesSettings {
            namespace: options.namespace.clone(),
            default_ttl: Some(options.default_ttl),
            redis_flush_size: options.redis_flush_size,
        },
        Arc::clone(transport),
        Arc::clone(&options.hooks),
        Arc::clone(&options.gate),
    );
    let counters = RedisCounters::new(
        Arc::clone(transport),
        options.namespace.clone(),
        options.default_ttl,
        Arc::clone(&options.hooks),
        Arc::clone(&options.gate),
    );
    let admin = Arc::new(RedisCacheAdmin::new(
        Arc::clone(transport),
        options.namespace.clone(),
        Arc::clone(&options.hooks),
        Arc::clone(&options.gate),
    ));
    (values, counters, admin)
}

fn with_default_socket_timeout(mut overrides: RedisOverrides) -> RedisOverrides {
    if overrides.socket_timeout.is_none() {
        overrides.socket_timeout = Some(Scalar::Value(SOCKET_TIMEOUT_SECONDS));
    }
    overrides
}

// redis-rs wraps the last seed error as an I/O error with only its display text in the detail.
fn handshake_timed_out(error: &LiveClientError) -> bool {
    let LiveClientError::Redis(source) = error else {
        return false;
    };
    source.is_timeout()
        || (source.is_io_error()
            && source.detail().is_some_and(|detail| {
                detail == RedisError::from(io::Error::from(io::ErrorKind::TimedOut)).to_string()
            }))
}

async fn read_version(transport: &RedisTransport) -> Result<RedisVersionValue, RedisCacheError> {
    let family = if let RedisClient::Cluster(record) = &transport.async_record {
        timeouts(record.socket_timeout, record.socket_connect_timeout)?;
        RedisCacheFamily::Cluster
    } else {
        RedisCacheFamily::Standalone
    };
    // A timed-out INFO can hold up later replies on a multiplexed connection.
    let opened = transport
        .factory
        .open_async(&transport.async_record, transport.pool.as_ref())
        .await;
    let reply = match opened {
        Ok(client) => client
            .query(&cmd("INFO"))
            .await
            .map_err(RedisAdminError::from)
            .and_then(|value| RedisCacheAdmin::decode_info(family, value)),
        Err(error) if family == RedisCacheFamily::Cluster && handshake_timed_out(&error) => {
            return Err(RedisCacheError::from(ClientReuseError::from(error)));
        }
        Err(error) => Err(RedisAdminError::from(error)),
    };
    let Ok(info) = reply else {
        tracing::debug!("the redis version could not be read");
        return Ok(RedisVersionValue::Text(UNKNOWN_VERSION.to_owned()));
    };
    Ok(match info.get("redis_version") {
        Some(InfoValue::Text(text)) => RedisVersionValue::Text(text.clone()),
        Some(InfoValue::Int(version)) => RedisVersionValue::Integer(*version),
        Some(InfoValue::Float(version)) => RedisVersionValue::Float(*version),
        _ => {
            tracing::debug!("the redis info reply carries no usable redis_version");
            RedisVersionValue::Text(UNKNOWN_VERSION.to_owned())
        }
    })
}

pub(crate) async fn startup_client(
    transport: &RedisTransport,
) -> Result<LiveAsyncClient, RedisAdminError> {
    // A timed-out PING can still have a reply pending, so each probe owns its connection.
    let opening = transport
        .factory
        .open_async(&transport.async_record, transport.pool.as_ref());
    let opened = match transport.async_record {
        RedisClient::Direct(_) | RedisClient::Url(_) => {
            let settings = &transport.settings;
            let limits = timeouts(settings.socket_timeout, settings.socket_connect_timeout)
                .map_err(|_source| RedisAdminError::StartupConnection)?;
            timeout(limits.connect, opening)
                .await
                .map_err(|_elapsed| RedisAdminError::StartupConnection)?
        }
        // Discovery can require several connections and commands, each with its own timeout.
        RedisClient::Cluster(_) | RedisClient::Sentinel(_) => opening.await,
    };
    // Hooks can inspect the cause, so give both a source-free diagnostic.
    opened.map_err(|source| {
        if let LiveClientError::NoSentinelMaster { .. } = source {
            RedisAdminError::SentinelDiscovery
        } else {
            RedisAdminError::StartupConnection
        }
    })
}

// A later PING can trigger discovery again on either a new or a reused client.
pub(crate) fn redact_service_name(error: &mut LiveClientError) {
    if let LiveClientError::NoSentinelMaster { service_name } = error {
        "[REDACTED]".clone_into(service_name);
    }
}
