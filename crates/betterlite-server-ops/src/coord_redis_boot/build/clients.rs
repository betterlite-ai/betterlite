use std::sync::Arc;

use betterlite_redis::cache_primitives::version::RedisVersionValue;
use betterlite_redis::list_operations::RedisListOperationsSettings;
use betterlite_redis::redis_client_factories::pool::{PoolConfig, build_connection_pool};
use betterlite_redis::redis_client_factories::{RedisClient, dispatch::build_client};
use betterlite_redis::redis_client_reuse::error::{ClientReuseError, InitializationError};
use betterlite_redis::redis_client_reuse::store::{AsyncTarget, ClientInitializer};
use betterlite_redis::redis_client_reuse::transport::{RedisCacheFamily, RedisTransport};
use betterlite_redis::redis_connection_settings::model::scalars::PassthroughValue;
use betterlite_redis::redis_connection_settings::secret_reads::ENVIRONMENT_KWARGS;
use betterlite_redis::redis_connection_settings::target::resolve_target;
use betterlite_secret_managers::secret_lookup::SecretValue;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use futures_util::{TryFutureExt as _, future::BoxFuture};
use redis::{InfoDict, cmd};
use secrecy::ExposeSecret;
use sha2::{Digest as _, Sha256};

use super::seeds::{configure_url, recheck_cluster};
use super::{
    BTreeMap, ClientKind, CoordRedisError, JsonValue, LiveRequest, RedisCache, RedisCacheError,
    RedisCacheWiring, RedisConnectionSettings, client_environment,
};
use crate::coord_redis_boot::init::{assemble, sync_startup_ping};

async fn pool(
    live: &LiveRequest,
) -> Result<Option<(RedisConnectionSettings, PoolConfig)>, CoordRedisError> {
    let LiveRequest(request, refs, secrets) = live;
    let (mut settings, copy) =
        client_environment(request, secrets, refs, ClientKind::Async).await?;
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
    fn resolve(&self) -> BoxFuture<'_, Result<AsyncTarget, ClientReuseError>> {
        let resolved = self.resolve_target();
        Box::pin(resolved.map_err(|_source| ClientReuseError::from(InitializationError)))
    }
}

impl LiveRequest {
    async fn resolve_target(&self) -> Result<AsyncTarget, CoordRedisError> {
        let Self(request, refs, secrets) = self;
        let standalone = request.family == RedisCacheFamily::Standalone;
        let resolved = if standalone { pool(self).await? } else { None };
        let kind = ClientKind::Async;
        let (mut settings, _) = client_environment(request, secrets, refs, kind).await?;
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
    mut args: JsonValue,
) -> Result<RedisCache, CoordRedisError> {
    let saved = Arc::new(live);
    let LiveRequest(request, references, secrets) = saved.as_ref();
    let (mut sync, _) = client_environment(request, secrets, references, ClientKind::Sync).await?;
    let fields = args.as_object_mut().ok_or(CoordRedisError::NotMapping)?;
    let excluded = ["namespace", "redis_flush_size", "startup_nodes"];
    fields.retain(|key, value| !value.is_null() && !excluded.contains(&key.as_str()));
    fields.remove("socket_timeout");
    let nodes = (request.family == RedisCacheFamily::Cluster).then_some(&sync.startup_nodes);
    let timeout = &request.overrides.socket_timeout;
    let bytes = serde_json::to_vec(&(fields, nodes, timeout, references))
        .map_err(|source| CoordRedisError::Overrides { source })?;
    let key = format!("async-redis-client-{}", hex::encode(Sha256::digest(&bytes)));
    recheck_cluster(&mut sync, secrets).await?;
    normalize_steps(&mut sync);
    let factory = Arc::clone(&wiring.factory);
    let store = Arc::clone(&wiring.store);
    let mut transport = RedisTransport::new(sync, request.family, factory, store, None)
        .map_err(RedisCacheError::from)?;
    Box::pin(transport.prepare(key, Arc::<LiveRequest>::clone(&saved)))
        .await
        .map_err(RedisCacheError::from)?;
    let _constructor_pool = pool(&saved).await?;
    let options = RedisListOperationsSettings {
        namespace: request.namespace.clone(),
        redis_version: Box::pin(server_version(wiring, &mut transport)).await,
        default_major_version: wiring.default_major_version,
    };
    Ok(assemble(transport, request, wiring, options))
}

async fn server_version(
    wiring: &RedisCacheWiring,
    transport: &mut RedisTransport,
) -> RedisVersionValue {
    let cluster = matches!(transport.async_record, RedisClient::Cluster(_));
    if cluster {
        sync_startup_ping(transport, wiring.hooks.as_ref()).await;
    }
    let info: Option<InfoDict> = match wiring
        .factory
        .open_async(&transport.async_record, None)
        .await
    {
        Ok(client) => client.query(&cmd("INFO")).await.ok(),
        Err(_source) => None,
    };
    if !cluster {
        sync_startup_ping(transport, wiring.hooks.as_ref()).await;
    }
    let version = info.and_then(|fields| fields.get("redis_version"));
    RedisVersionValue::Text(version.unwrap_or_else(|| "Unknown".to_owned()))
}

pub(super) async fn environment_args(
    secrets: &LiveSecrets,
) -> Result<(BTreeMap<String, String>, JsonValue), CoordRedisError> {
    let mut copy = BTreeMap::new();
    let mut args = Vec::new();
    for key in ENVIRONMENT_KWARGS {
        let name = format!("REDIS_{}", key.to_uppercase());
        // Only the settings resolver needs text. The cache key distinguishes text credentials from booleans.
        let value = match secrets.secret(&name).await? {
            Some(SecretValue::Text(text)) => {
                copy.insert(name, text.expose_secret().to_owned());
                JsonValue::String(text.expose_secret().to_owned())
            }
            Some(SecretValue::Bool(flag)) => {
                copy.insert(name, flag.to_string());
                JsonValue::Bool(flag)
            }
            None => continue,
        };
        args.push((key.to_owned(), value));
    }
    Ok((copy, args.into_iter().collect()))
}

fn normalize_steps(settings: &mut RedisConnectionSettings) {
    let option = settings.passthrough.get_mut("reinitialize_steps");
    if let Some(PassthroughValue::Number(number)) = option
        && let Some(steps) = number.as_i64()
    {
        *number = serde_json::Number::from(u32::try_from(steps.unsigned_abs()).unwrap_or_default());
    }
}
