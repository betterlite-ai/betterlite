use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_redis::cache_primitives::version::RedisVersionValue;
use betterlite_redis::redis_cache::RedisCache;
use betterlite_redis::redis_cache::error::RedisCacheError;
use betterlite_redis::redis_client_factories::pool::{PoolConfig, build_connection_pool};
use betterlite_redis::redis_client_factories::{RedisClient, cluster, dispatch::build_client};
use betterlite_redis::redis_client_reuse::cache_key::{
    async_client_cache_key, constructor_cache_key,
};
use betterlite_redis::redis_client_reuse::error::ClientReuseError;
use betterlite_redis::redis_client_reuse::store::{AsyncTarget, ClientInitializer};
use betterlite_redis::redis_client_reuse::transport::{RedisCacheFamily, RedisTransport};
use betterlite_redis::redis_connection_settings::model::settings::{
    ClientKind, RedisConnectionSettings,
};
use betterlite_redis::redis_connection_settings::target::resolve_target;
use betterlite_redis::redis_live_client::LiveAsyncClient;
use futures_util::future::BoxFuture;
use redis::{InfoDict, cmd};
use secrecy::ExposeSecret;

use super::seeds::{configure_url, discover, recheck_cluster};
use super::{LiveRequest, client_environment};
use crate::coord_redis_boot::error::CoordRedisError;
use crate::coord_redis_boot::init::{assemble, setup_health_pings};
use crate::redis_cache_wiring::build::RedisCacheWiring;

async fn pool(
    live: &LiveRequest,
) -> Result<Option<(RedisConnectionSettings, PoolConfig)>, CoordRedisError> {
    let (mut settings, copy) = client_environment(
        &live.request,
        &live.secrets,
        &live.references,
        ClientKind::Async,
    )
    .await?;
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
        if let Some((pooled, config)) = resolved
            && settings.startup_nodes.is_none()
            && (settings.url.is_some()
                || settings.sentinel_nodes.as_ref().is_none_or(Vec::is_empty))
        {
            pool = Some(config);
            settings = pooled;
        } else if settings.startup_nodes.is_none() {
            configure_url(&mut settings)?;
        }
        let record = if settings.startup_nodes.as_ref().is_some_and(Vec::is_empty) {
            cluster::build(&settings, kind).map(RedisClient::Cluster)
        } else {
            build_client(&settings, kind)
        }
        .map_err(RedisCacheError::from)?;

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
) -> Result<RedisCache, CoordRedisError> {
    let saved = Arc::new(live);
    let LiveRequest {
        request,
        references,
        secrets,
    } = saved.as_ref();
    let (mut sync, _) = client_environment(request, secrets, references, ClientKind::Sync).await?;
    recheck_cluster(&mut sync, secrets).await?;
    let mut record = build_client(&sync, ClientKind::Sync).map_err(RedisCacheError::from)?;
    let factory = Arc::clone(&wiring.factory);
    let discovery = Box::pin(discover(&factory, &mut record, &mut sync)).await?;
    // RedisClusterCache keeps the constructor pool. RedisCache creates a fresh one on a miss.
    let constructor_pool = pool(&saved).await?;
    let version = Box::pin(server_version(wiring, &record, discovery)).await;
    let store = Arc::clone(&wiring.store);
    let records = (record.clone(), record.clone());
    let mut transport = RedisTransport::from_records(sync, request.family, factory, store, records);
    let sync_key = transport.cache_key.clone();
    let key = constructor_cache_key(&request.overrides, references)
        .map_err(|source| CoordRedisError::Overrides { source })?;
    let source = SavedArguments {
        live: Arc::clone(&saved),
        constructor_pool,
    };
    let prepared = transport.prepare(key, Box::new(source)).await;
    let same_target = sync_key == async_client_cache_key(&transport.settings);
    let cache = assemble(transport, request, wiring, version);
    Box::pin(setup_health_pings(
        &cache,
        wiring,
        &record,
        prepared,
        same_target,
    ))
    .await;
    Ok(cache)
}

async fn server_version(
    wiring: &RedisCacheWiring,
    record: &RedisClient,
    discovery: Option<LiveAsyncClient>,
) -> RedisVersionValue {
    let info = if let Some(cluster) = discovery {
        let nodes: BTreeMap<String, InfoDict> =
            cluster.query(&cmd("INFO")).await.unwrap_or_default();
        nodes.into_values().next()
    } else {
        match wiring.factory.open_async(record, None).await {
            Ok(client) => client.query(&cmd("INFO")).await.ok(),
            Err(_source) => None,
        }
    };
    let version = info.and_then(|fields| fields.get("redis_version"));
    RedisVersionValue::Text(version.unwrap_or_else(|| "Unknown".to_owned()))
}
