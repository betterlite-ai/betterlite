use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_redis::cache_primitives::version::RedisVersionValue;
use betterlite_redis::redis_cache::RedisCache;
use betterlite_redis::redis_cache::error::RedisCacheError;
use betterlite_redis::redis_client_factories::pool::{PoolConfig, build_connection_pool};
use betterlite_redis::redis_client_factories::{RedisClient, dispatch::build_client};
use betterlite_redis::redis_client_reuse::cache_key::async_client_cache_key;
use betterlite_redis::redis_client_reuse::error::ClientReuseError;
use betterlite_redis::redis_client_reuse::store::{AsyncTarget, ClientInitializer};
use betterlite_redis::redis_client_reuse::transport::{RedisCacheFamily, RedisTransport};
use betterlite_redis::redis_connection_settings::model::scalars::PassthroughValue;
use betterlite_redis::redis_connection_settings::model::settings::{
    ClientKind, RedisConnectionSettings,
};
use betterlite_redis::redis_connection_settings::secret_reads::ENVIRONMENT_KWARGS;
use betterlite_redis::redis_connection_settings::target::resolve_target;
use futures_util::future::BoxFuture;
use redis::{InfoDict, cmd};
use secrecy::ExposeSecret;
use serde::Serialize;
use sha2::{Digest as _, Sha256};

use super::seeds::{configure_url, discover, recheck_cluster};
use super::{LiveRequest, client_environment};
use crate::coord_redis_boot::error::CoordRedisError;
use crate::coord_redis_boot::init::{assemble, setup_health_pings};
use crate::redis_cache_wiring::build::RedisCacheWiring;

async fn pool(
    live: &LiveRequest,
) -> Result<Option<(RedisConnectionSettings, PoolConfig)>, CoordRedisError> {
    let kind = ClientKind::Async;
    let (mut settings, copy) =
        client_environment(&live.request, &live.secrets, &live.references, kind).await?;
    if settings.startup_nodes.is_some() {
        return Ok(None);
    }
    configure_url(&mut settings)?;
    let sentinel = settings.sentinel_nodes.as_deref();
    let url = settings.url.as_ref().map(ExposeSecret::expose_secret);
    let target = resolve_target(None, sentinel, url, settings.host.as_deref())?;
    let config = build_connection_pool(&settings, target, &copy).map_err(RedisCacheError::from)?;
    Ok(config.map(|value| (settings, value)))
}

struct SavedArguments {
    live: Arc<LiveRequest>,
    constructor_pool: Option<(RedisConnectionSettings, PoolConfig)>,
}

impl ClientInitializer for SavedArguments {
    fn resolve(&self) -> BoxFuture<'_, Result<Box<AsyncTarget>, ClientReuseError>> {
        Box::pin(async {
            // Settings errors can quote manager replies, so the shared client exposes only the failure category.
            self.resolve_target()
                .await
                .map(Box::new)
                .map_err(|_source| ClientReuseError::Initialization)
        })
    }
}

impl SavedArguments {
    async fn resolve_target(&self) -> Result<AsyncTarget, CoordRedisError> {
        let live = self.live.as_ref();
        let resolved = match live.request.family {
            RedisCacheFamily::Cluster => self.constructor_pool.clone(),
            RedisCacheFamily::Standalone => pool(live).await?,
        };
        let kind = ClientKind::Async;
        let (mut settings, _) =
            client_environment(&live.request, &live.secrets, &live.references, kind).await?;
        let mut pool = None;
        if let Some(nodes) = &settings.startup_nodes {
            nodes.first().ok_or(CoordRedisError::MissingTarget)?;
            let options = &mut settings.passthrough;
            let path = matches!(options.get("path"), Some(PassthroughValue::Text(path)) if !path.is_empty());
            if settings.db.unwrap_or_default() != 0 || path {
                return Err(CoordRedisError::MissingTarget);
            }
            if let Some(PassthroughValue::Number(number)) = options.get_mut("reinitialize_steps")
                && let Some(steps) = number.as_i64()
            {
                // A negative divisor has the same multiples. Larger periods exceed the isolation counter.
                *number = serde_json::Number::from(
                    u32::try_from(steps.unsigned_abs()).unwrap_or_default(),
                );
            }
        } else if let Some((pooled, config)) = resolved
            && (settings.url.is_some()
                || settings.sentinel_nodes.as_ref().is_none_or(Vec::is_empty))
        {
            pool = Some(config);
            settings = pooled;
        } else {
            configure_url(&mut settings)?;
        }
        let record = build_client(&settings, kind).map_err(RedisCacheError::from)?;
        Ok(AsyncTarget {
            settings,
            record,
            pool,
        })
    }
}

pub(super) async fn connect(
    live: LiveRequest,
    wiring: &RedisCacheWiring,
    key: String,
) -> Result<RedisCache, CoordRedisError> {
    let saved = Arc::new(live);
    let LiveRequest {
        request,
        references,
        secrets,
    } = saved.as_ref();
    let (mut sync, _) = client_environment(request, secrets, references, ClientKind::Sync).await?;
    recheck_cluster(&mut sync, secrets).await?;
    let record = build_client(&sync, ClientKind::Sync).map_err(RedisCacheError::from)?;
    let factory = Arc::clone(&wiring.factory);
    let (probe, discovery) = Box::pin(discover(&factory, record)).await?;
    // RedisClusterCache keeps the constructor pool. RedisCache creates a fresh one on a miss.
    let constructor_pool = pool(&saved).await?;
    let version = Box::pin(server_version(wiring, &probe)).await;
    let store = Arc::clone(&wiring.store);
    let records = (probe.clone(), probe);
    let mut transport = RedisTransport::from_records(sync, request.family, factory, store, records);
    let sync_key = transport.cache_key.clone();
    let source = SavedArguments {
        live: Arc::clone(&saved),
        constructor_pool,
    };
    let prepared = transport.prepare(key, Box::new(source), discovery).await;
    let same_target = sync_key == async_client_cache_key(&transport.settings);
    let cache = assemble(transport, request, wiring, version);
    Box::pin(setup_health_pings(&cache, prepared, same_target)).await;
    Ok(cache)
}

async fn server_version(wiring: &RedisCacheWiring, probe: &RedisClient) -> RedisVersionValue {
    let info: Option<InfoDict> = match wiring.factory.open_async(probe, None).await {
        Ok(client) => client.query(&cmd("INFO")).await.ok(),
        Err(_source) => None,
    };
    let version = info.and_then(|fields| fields.get("redis_version"));
    RedisVersionValue::Text(version.unwrap_or_else(|| "Unknown".to_owned()))
}

// Hash the original constructor fields before any manager reference is replaced by its rotating value.
pub(in crate::coord_redis_boot) fn constructor_cache_key<T>(
    args: &T,
) -> Result<String, CoordRedisError>
where
    T: Serialize + ?Sized,
{
    let bytes = serde_json::to_vec(args).map_err(|source| CoordRedisError::Overrides { source })?;
    let hash = hex::encode(Sha256::digest(&bytes));
    Ok(format!("async-redis-client-{hash}"))
}

pub(super) fn environment_key(copy: &BTreeMap<String, String>) -> Result<String, CoordRedisError> {
    let args = ENVIRONMENT_KWARGS.map(|key| copy.get(&format!("REDIS_{}", key.to_uppercase())));
    constructor_cache_key(args.as_slice())
}
