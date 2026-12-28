use std::collections::BTreeMap;

use betterlite_config::sections::settings::JsonValue;
use betterlite_redis::redis_cache::RedisCache;
use betterlite_redis::redis_cache::error::RedisCacheError;
use betterlite_redis::redis_client_reuse::transport::RedisCacheFamily;
use betterlite_redis::redis_connection_settings::environment::EnvironmentLookup;
use betterlite_redis::redis_connection_settings::error::RedisSettingsError;
use betterlite_redis::redis_connection_settings::model::nodes::StartupNodesInput;
use betterlite_redis::redis_connection_settings::model::scalars::FloatOrText;
use betterlite_redis::redis_connection_settings::model::settings::{
    ClientKind, RedisConnectionSettings, RedisOverrides,
};
use betterlite_redis::redis_connection_settings::resolve::resolve_redis_kwargs;
use betterlite_redis::redis_connection_settings::secret_reads::{ReadProbe, read_through_manager};
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use betterlite_secret_managers::secret_lookup::text_to_bool;
use secrecy::ExposeSecret as _;
use serde::de::Error as _;

use super::env_refs::{References, inferred_overrides, recheck_cluster, redis_text};
use super::error::CoordRedisError;
use super::init::split_cluster;
use crate::redis_cache_wiring::build::{RedisCacheRequest, RedisCacheWiring};
use betterlite_server_management::proxy_request_contracts::coordination_redis::CoordinationRedisParams;

pub const REDIS_CLUSTER_NODES: &str = "REDIS_CLUSTER_NODES";
const REDIS_SENTINEL_NODES: &str = "REDIS_SENTINEL_NODES";
pub(super) const CACHE_TIMEOUT: FloatOrText = FloatOrText::Value(5.0_f64);

// litellm only branches on cluster mode for a non-empty node list; an empty or absent REDIS_CLUSTER_NODES keeps the plain client.
pub fn usage_family<E>(
    params: &CoordinationRedisParams,
    env: &E,
) -> Result<RedisCacheFamily, CoordRedisError>
where
    E: EnvironmentLookup + ?Sized,
{
    match params.startup_nodes.as_ref() {
        Some(nodes) if nodes.is_empty() => Ok(RedisCacheFamily::Standalone),
        Some(_) => Ok(RedisCacheFamily::Cluster),
        None => env_family(env),
    }
}

pub fn env_family<E>(env: &E) -> Result<RedisCacheFamily, CoordRedisError>
where
    E: EnvironmentLookup + ?Sized,
{
    let Some(text) = node_list(env, REDIS_CLUSTER_NODES) else {
        return Ok(RedisCacheFamily::Standalone);
    };
    let parsed: JsonValue =
        serde_json::from_str(&text).map_err(|source| CoordRedisError::ClusterNodes { source })?;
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
    let request = usage_request(params, secrets).await?;
    let mut client = client_environment(&request, secrets, Vec::new()).await?;
    drop(recheck_cluster(&request, &mut client, secrets).await?);
    Ok((client.copy, request.family))
}

// The proxy hands the nodes that selected RedisClusterCache to its constructor, even if the manager changes.
pub(super) async fn usage_request(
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

pub(super) struct ClientEnvironment {
    pub(super) copy: BTreeMap<String, String>,
    pub(super) settings: RedisConnectionSettings,
    references: References,
}

pub(super) async fn client_environment(
    request: &RedisCacheRequest,
    secrets: &LiveSecrets,
    references: References,
) -> Result<ClientEnvironment, CoordRedisError> {
    let mut answers = BTreeMap::new();
    for (field, source) in &references {
        answers.insert(field.clone(), redis_text(secrets, source).await?);
    }
    // With constructor nodes, only init_redis_cluster rechecks the environment after resolution.
    if request.family == RedisCacheFamily::Cluster {
        answers.insert(REDIS_CLUSTER_NODES.to_owned(), None);
    }
    let (mut copy, resolved) = read_through_manager(secrets, |probe| {
        let reads = ClientReads(probe, &answers);
        resolve_redis_kwargs(request.overrides.clone(), ClientKind::Async, &reads)
    })
    .await?;
    let settings = resolved.map_err(RedisCacheError::from)?;
    for (name, value) in answers {
        match value {
            Some(text) => copy.insert(name, text),
            None => copy.remove(&name),
        };
    }
    Ok(ClientEnvironment {
        copy,
        settings,
        references,
    })
}

struct ClientReads<'read>(
    &'read ReadProbe<'read>,
    &'read BTreeMap<String, Option<String>>,
);

impl EnvironmentLookup for ClientReads<'_> {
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
    let client = client_environment(&request, secrets, Vec::new()).await?;
    build_selected(request, client, wiring, secrets).await
}

pub(super) async fn build_selected(
    request: RedisCacheRequest,
    mut client: ClientEnvironment,
    wiring: &RedisCacheWiring,
    secrets: &LiveSecrets,
) -> Result<RedisCache, CoordRedisError> {
    let infer_nodes = request.family == RedisCacheFamily::Standalone;
    if let Some(sync) = recheck_cluster(&request, &mut client, secrets).await?
        && (infer_nodes || client.settings.startup_nodes != sync.startup_nodes)
    {
        if infer_nodes {
            client = client_environment(&request, secrets, client.references).await?;
        }
        return split_cluster(request, wiring, client, sync)
            .await
            .map_err(CoordRedisError::from);
    }
    Ok(wiring.build(request, &client.copy).await?)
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
    let (request, client) = fallback_request(secrets).await?;
    let cache = build_selected(request, client, wiring, secrets).await?;
    Ok(Some(cache))
}

// The presence check, constructor arguments and client settings are independent manager reads.
pub(super) async fn fallback_request(
    secrets: &LiveSecrets,
) -> Result<(RedisCacheRequest, ClientEnvironment), CoordRedisError> {
    let (_copy, inferred) = read_through_manager(secrets, inferred_request).await?;
    let (request, references) = inferred?;
    let client = client_environment(&request, secrets, references).await?;
    Ok((request, client))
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
