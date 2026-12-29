use std::{collections::BTreeMap, sync::Arc, time::Duration};

use betterlite_config::sections::settings::JsonValue;
use betterlite_redis::redis_cache::RedisCache;
use betterlite_redis::redis_cache::error::RedisCacheError;
use betterlite_redis::redis_client_factories::pool::{PoolConfig, build_connection_pool};
use betterlite_redis::redis_client_factories::{RedisClient, cluster, dispatch::build_client};
use betterlite_redis::redis_client_reuse::error::ClientReuseError;
use betterlite_redis::redis_client_reuse::transport::{RedisCacheFamily, RedisTransport};
use betterlite_redis::redis_connection_settings::environment::EnvironmentLookup;
use betterlite_redis::redis_connection_settings::error::RedisSettingsError;
use betterlite_redis::redis_connection_settings::model::nodes::StartupNodesInput;
use betterlite_redis::redis_connection_settings::model::scalars::FloatOrText;
use betterlite_redis::redis_connection_settings::model::settings::{
    ClientKind, RedisConnectionSettings, RedisOverrides,
};
use betterlite_redis::redis_connection_settings::resolve::resolve_redis_kwargs;
use betterlite_redis::redis_connection_settings::secret_reads::{ReadProbe, read_through_manager};
use betterlite_redis::redis_connection_settings::target::resolve_target;
use betterlite_redis::redis_live_client::LiveClientError;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use betterlite_secret_managers::secret_lookup::text_to_bool;
use secrecy::ExposeSecret;

use super::env_refs::{References, inferred_overrides, parse_url, recheck_cluster, redis_text};
use super::error::CoordRedisError;
use super::init::{finish, finish_discovery};
use crate::cache_settings_read::view::carries_value;
use crate::redis_cache_wiring::build::{RedisCacheRequest, RedisCacheWiring};
use betterlite_server_management::proxy_request_contracts::coordination_redis::CoordinationRedisParams;

pub const REDIS_CLUSTER_NODES: &str = "REDIS_CLUSTER_NODES";
const REDIS_SENTINEL_NODES: &str = "REDIS_SENTINEL_NODES";
pub(super) const CACHE_TIMEOUT: FloatOrText = FloatOrText::Value(5.0);

// The proxy chooses a cache family once. Later client reads can choose a different target.
pub fn usage_family<E: EnvironmentLookup + ?Sized>(
    params: &CoordinationRedisParams,
    env: &E,
) -> Result<RedisCacheFamily, CoordRedisError> {
    match params.startup_nodes.as_ref() {
        Some(nodes) if nodes.is_empty() => Ok(RedisCacheFamily::Standalone),
        Some(_) => Ok(RedisCacheFamily::Cluster),
        None => env_family(env),
    }
}

pub fn env_family<E: EnvironmentLookup + ?Sized>(
    env: &E,
) -> Result<RedisCacheFamily, CoordRedisError> {
    let Some(text) = node_list(env, REDIS_CLUSTER_NODES) else {
        return Ok(RedisCacheFamily::Standalone);
    };
    let parsed: JsonValue =
        serde_json::from_str(&text).map_err(|source| CoordRedisError::ClusterNodes { source })?;
    Ok(if carries_value(&parsed) {
        RedisCacheFamily::Cluster
    } else {
        RedisCacheFamily::Standalone
    })
}

#[must_use]
pub fn env_has_redis_target<E: EnvironmentLookup + ?Sized>(env: &E) -> bool {
    env.lookup("REDIS_HOST").is_some()
        || env.lookup("REDIS_URL").is_some()
        || node_list(env, REDIS_CLUSTER_NODES).is_some()
        || node_list(env, REDIS_SENTINEL_NODES).is_some()
}

// get_secret_str turns the exact "true"/"false" texts into bools and then answers None, so such a value names no node list.
fn node_list<E: EnvironmentLookup + ?Sized>(env: &E, name: &str) -> Option<String> {
    env.lookup(name)
        .filter(|text| text_to_bool(text.as_str()).is_none())
}

pub async fn usage_reads(
    params: &CoordinationRedisParams,
    secrets: &LiveSecrets,
) -> Result<(BTreeMap<String, String>, RedisCacheFamily), CoordRedisError> {
    let request = usage_request(params, secrets).await?;
    let (_settings, copy) = client_environment(&request, secrets, &[], ClientKind::Async).await?;
    Ok((copy, request.family))
}

// The proxy hands the nodes that selected RedisClusterCache to its constructor.
async fn usage_request(
    params: &CoordinationRedisParams,
    secrets: &LiveSecrets,
) -> Result<RedisCacheRequest, CoordRedisError> {
    let mut selection = BTreeMap::new();
    if params.startup_nodes.is_none()
        && let Some(nodes) = secrets.secret_str(REDIS_CLUSTER_NODES).await?
    {
        let text = nodes.expose_secret().to_owned();
        selection.insert(REDIS_CLUSTER_NODES.to_owned(), text);
    }
    let family = usage_family(params, &selection)?;
    let mut request = usage_cache_request(params, family)?;
    if family == RedisCacheFamily::Cluster
        && let Some(nodes) = selection.remove(REDIS_CLUSTER_NODES)
    {
        request.overrides.startup_nodes = Some(StartupNodesInput::Text(nodes));
    }
    Ok(request)
}

pub(super) async fn client_environment(
    request: &RedisCacheRequest,
    secrets: &LiveSecrets,
    references: &[(String, String)],
    kind: ClientKind,
) -> Result<(RedisConnectionSettings, BTreeMap<String, String>), CoordRedisError> {
    let mut answers = BTreeMap::new();
    for (field, source) in references {
        answers.insert(field.clone(), redis_text(secrets, source).await?);
    }
    // Keep the selected manager answer in the copy, but discard stale environment nodes for explicit lists.
    if request.family == RedisCacheFamily::Cluster {
        let selected = match &request.overrides.startup_nodes {
            Some(StartupNodesInput::Text(nodes)) => Some(nodes.clone()),
            Some(StartupNodesInput::Value(_)) | None => None,
        };
        answers.insert(REDIS_CLUSTER_NODES.to_owned(), selected);
    }
    let (mut copy, resolved) = read_through_manager(secrets, |probe| {
        let reads = Reads(probe, &answers);
        resolve_redis_kwargs(request.overrides.clone(), kind, &reads)
    })
    .await?;
    let settings = resolved.map_err(RedisCacheError::from)?;
    for (field, seconds) in [
        ("socket_connect_timeout", settings.socket_connect_timeout),
        ("socket_timeout", settings.socket_timeout),
    ] {
        if seconds.is_some_and(|value| Duration::try_from_secs_f64(value).is_err()) {
            let error = LiveClientError::InvalidSetting { field };
            return Err(CoordRedisError::from(RedisCacheError::from(error)));
        }
    }
    for (name, value) in answers {
        match value {
            Some(text) => copy.insert(name, text),
            None => copy.remove(&name),
        };
    }
    Ok((settings, copy))
}

struct Reads<'io>(&'io ReadProbe<'io>, &'io BTreeMap<String, Option<String>>);

impl EnvironmentLookup for Reads<'_> {
    fn lookup(&self, name: &str) -> Option<String> {
        let Self(probe, answers) = self;
        answers
            .get(name)
            .cloned()
            .unwrap_or_else(|| probe.lookup(name))
    }
}

pub async fn build_usage_redis(
    params: &CoordinationRedisParams,
    wiring: &RedisCacheWiring,
    secrets: &LiveSecrets,
) -> Result<RedisCache, CoordRedisError> {
    let request = usage_request(params, secrets).await?;
    Box::pin(connect(request, &[], wiring, secrets)).await
}

pub(crate) async fn live_target(secrets: &LiveSecrets) -> Result<bool, RedisSettingsError> {
    let (_copy, present) =
        read_through_manager(secrets, |probe| env_has_redis_target(probe)).await?;
    Ok(present)
}

pub async fn build_from_live_environment(
    wiring: &RedisCacheWiring,
    secrets: &LiveSecrets,
) -> Result<Option<RedisCache>, CoordRedisError> {
    if !live_target(secrets).await? {
        return Ok(None);
    }
    let (_copy, inferred) = read_through_manager(secrets, inferred_request).await?;
    let (request, references) = inferred?;
    let cache = Box::pin(connect(request, &references, wiring, secrets)).await?;
    Ok(Some(cache))
}

pub(super) fn inferred_request(
    probe: &ReadProbe<'_>,
) -> Result<(RedisCacheRequest, References), CoordRedisError> {
    let family = env_family(probe)?;
    let (overrides, references) = inferred_overrides(probe, family)?;
    let request = RedisCacheRequest {
        overrides,
        family,
        namespace: None,
        redis_flush_size: None,
    };
    Ok((request, references))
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
    carried.startup_nodes = carried.startup_nodes.filter(|nodes| !nodes.is_empty());
    let namespace = carried.extra.remove("namespace");
    let flush = carried.extra.remove("redis_flush_size");
    carried.extra.retain(|_key, value| !value.is_null());
    let mut overrides = serde_json::to_value(carried)
        .and_then(serde_json::from_value::<RedisOverrides>)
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
        namespace: namespace.and_then(|value| value.as_str().map(str::to_owned)),
        redis_flush_size: flush.and_then(|size| usize::try_from(size.as_u64()?).ok()),
    })
}

async fn pool(
    request: &RedisCacheRequest,
    secrets: &LiveSecrets,
    references: &[(String, String)],
) -> Result<Option<(RedisConnectionSettings, PoolConfig)>, CoordRedisError> {
    let (mut settings, copy) =
        client_environment(request, secrets, references, ClientKind::Async).await?;
    if settings.startup_nodes.is_some() {
        return Ok(None);
    }
    if let Some(url) = settings.url.take() {
        parse_url(&mut settings, &url)?;
        settings.url = Some(url);
    }
    let sentinel = settings.sentinel_nodes.as_deref();
    let url = settings.url.as_ref().map(ExposeSecret::expose_secret);
    let target = resolve_target(None, sentinel, url, settings.host.as_deref())?;
    let config = build_connection_pool(&settings, target, &copy).map_err(RedisCacheError::from)?;
    Ok(config.map(|value| (settings, value)))
}

async fn connect(
    request: RedisCacheRequest,
    references: &[(String, String)],
    wiring: &RedisCacheWiring,
    secrets: &LiveSecrets,
) -> Result<RedisCache, CoordRedisError> {
    let (mut sync, _) = client_environment(&request, secrets, references, ClientKind::Sync).await?;
    recheck_cluster(&mut sync, secrets).await?;
    let mut record = build_client(&sync, ClientKind::Sync).map_err(RedisCacheError::from)?;
    let factory = Arc::clone(&wiring.factory);
    let discovery = if matches!(record, RedisClient::Cluster(_)) {
        let opened = factory.open_async(&record, None).await;
        Some(opened.map_err(|source| RedisCacheError::from(ClientReuseError::Live(source)))?)
    } else {
        None
    };
    // RedisClusterCache keeps the constructor pool. RedisCache creates a fresh one on a miss.
    let mut resolved = pool(&request, secrets, references).await?;
    let version = Box::pin(finish_discovery(wiring, &mut record, discovery)).await?;
    if let RedisClient::Cluster(topology) = &record {
        sync.startup_nodes = Some(topology.startup_nodes.clone());
    }
    if request.family == RedisCacheFamily::Standalone {
        resolved = pool(&request, secrets, references).await?;
    }
    let kind = ClientKind::Async;
    let (mut settings, _) = client_environment(&request, secrets, references, kind).await?;
    let store = Arc::clone(&wiring.store);
    let mut transport = RedisTransport::new(sync, request.family, factory, store, None)
        .map_err(RedisCacheError::from)?;
    if let Some((pooled, config)) = resolved
        && settings.startup_nodes.is_none()
        && (settings.url.is_some() || settings.sentinel_nodes.as_ref().is_none_or(Vec::is_empty))
    {
        transport.pool = Some(config);
        settings = pooled;
    }
    transport.async_record = if settings.startup_nodes.as_ref().is_some_and(Vec::is_empty) {
        cluster::build(&settings, kind).map(RedisClient::Cluster)
    } else {
        build_client(&settings, kind)
    }
    .map_err(RedisCacheError::from)?;
    transport.settings = settings;
    Ok(Box::pin(finish(transport, request, wiring, &record, version)).await)
}
