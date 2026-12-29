use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_config::sections::settings::JsonValue;
use betterlite_redis::cache_primitives::version::RedisVersionValue;
use betterlite_redis::redis_cache::RedisCache;
use betterlite_redis::redis_cache::error::RedisCacheError;
use betterlite_redis::redis_client_factories::pool::{PoolConfig, build_connection_pool};
use betterlite_redis::redis_client_factories::{RedisClient, dispatch::build_client};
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
use sha2::{Digest as _, Sha256};

use super::seeds::{configure_url, recheck_cluster};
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

impl ClientInitializer for LiveRequest {
    fn resolve(&self) -> BoxFuture<'_, Result<Box<AsyncTarget>, ClientReuseError>> {
        Box::pin(async {
            // Settings errors can quote manager replies, so the shared client exposes only the failure category.
            let target = self.resolve_target().await;
            target.map_err(|_source| ClientReuseError::Initialization)
        })
    }
}

impl LiveRequest {
    fn cache_key(
        &self,
        args: &mut JsonValue,
        sync: &RedisConnectionSettings,
    ) -> Result<String, CoordRedisError> {
        let fields = args.as_object_mut().ok_or(CoordRedisError::NotMapping)?;
        fields.retain(|_key, value| !value.is_null());
        fields.remove("namespace");
        fields.remove("redis_flush_size");
        fields.remove("startup_nodes");
        fields.remove("socket_timeout");
        let nodes =
            (self.request.family == RedisCacheFamily::Cluster).then_some(&sync.startup_nodes);
        let timeout = &self.request.overrides.socket_timeout;
        let bytes = serde_json::to_vec(&(fields, nodes, timeout, &self.references))
            .map_err(|source| CoordRedisError::Overrides { source })?;
        let hash = hex::encode(Sha256::digest(&bytes));
        Ok(format!("async-redis-client-{hash}"))
    }

    async fn resolve_target(&self) -> Result<Box<AsyncTarget>, CoordRedisError> {
        let resolved = match self.request.family {
            RedisCacheFamily::Cluster => None,
            RedisCacheFamily::Standalone => pool(self).await?,
        };
        let kind = ClientKind::Async;
        let (mut settings, _) =
            client_environment(&self.request, &self.secrets, &self.references, kind).await?;
        let mut pool = None;
        if let Some(nodes) = &settings.startup_nodes {
            nodes.first().ok_or(CoordRedisError::MissingTarget)?;
            let options = &settings.passthrough;
            let path = matches!(options.get("path"), Some(PassthroughValue::Text(path)) if !path.is_empty());
            if settings.db.unwrap_or_default() != 0 || path {
                return Err(CoordRedisError::MissingTarget);
            }
            normalize_steps(&mut settings);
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
        Ok(Box::new(AsyncTarget {
            settings,
            record,
            pool,
        }))
    }
}

pub(super) async fn connect(
    live: LiveRequest,
    wiring: &RedisCacheWiring,
    mut args: JsonValue,
) -> Result<RedisCache, CoordRedisError> {
    let saved = Arc::new(live);
    let request = &saved.request;
    let secrets = &saved.secrets;
    let references = &saved.references;
    let (mut sync, _) = client_environment(request, secrets, references, ClientKind::Sync).await?;
    let key = saved.cache_key(&mut args, &sync)?;
    recheck_cluster(&mut sync, secrets).await?;
    normalize_steps(&mut sync);
    let factory = Arc::clone(&wiring.factory);
    let store = Arc::clone(&wiring.store);
    let mut transport = RedisTransport::new(sync, request.family, factory, store, None)
        .map_err(RedisCacheError::from)?;
    let source: Arc<dyn ClientInitializer> = Arc::<LiveRequest>::clone(&saved);
    let health = Box::pin(transport.prepare(key, Arc::clone(&source)))
        .await
        .map_err(RedisCacheError::from)?;
    let _constructor_pool = pool(&saved).await?;
    let version = Box::pin(server_version(wiring, &transport.async_record)).await;
    let cache = assemble(transport, request, wiring, version);
    Box::pin(setup_health_pings(&cache, health, source)).await;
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

pub(super) fn environment_args(copy: &BTreeMap<String, String>) -> JsonValue {
    ENVIRONMENT_KWARGS
        .into_iter()
        .filter_map(|key| {
            let value = copy.get(&format!("REDIS_{}", key.to_uppercase()))?;
            Some((key.to_owned(), JsonValue::String(value.clone())))
        })
        .collect()
}

fn normalize_steps(settings: &mut RedisConnectionSettings) {
    let option = settings.passthrough.get_mut("reinitialize_steps");
    if let Some(PassthroughValue::Number(number)) = option
        && let Some(steps) = number.as_i64()
    {
        // Negative divisors have the same multiples and longer periods exceed the isolation counter.
        *number = serde_json::Number::from(u32::try_from(steps.unsigned_abs()).unwrap_or_default());
    }
}
