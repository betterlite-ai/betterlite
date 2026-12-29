pub(super) mod clients;
pub(super) mod seeds;

use std::collections::BTreeMap;
use std::time::Duration;

use betterlite_config::sections::settings::JsonValue;
use betterlite_redis::redis_cache::RedisCache;
use betterlite_redis::redis_cache::error::RedisCacheError;
use betterlite_redis::redis_client_reuse::transport::RedisCacheFamily;
use betterlite_redis::redis_connection_settings::environment::EnvironmentLookup;
use betterlite_redis::redis_connection_settings::error::RedisSettingsError;
use betterlite_redis::redis_connection_settings::model::nodes::StartupNodesInput;
use betterlite_redis::redis_connection_settings::model::scalars::FloatOrText;
use betterlite_redis::redis_connection_settings::model::settings::RedisConnectionSettings;
use betterlite_redis::redis_connection_settings::model::settings::{ClientKind, RedisOverrides};
use betterlite_redis::redis_connection_settings::resolve::{ClientMode, resolve_redis_kwargs};
use betterlite_redis::redis_connection_settings::secret_reads::ENVIRONMENT_KWARGS;
use betterlite_redis::redis_connection_settings::secret_reads::{ReadProbe, read_through_manager};
use betterlite_redis::redis_live_client::LiveClientError;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use betterlite_secret_managers::secret_lookup::text_to_bool;
use secrecy::ExposeSecret as _;
use serde::de::Error as _;

use self::clients::{connect, constructor_cache_key};
use super::env_refs::{References, inferred_overrides, redis_text};
use super::error::CoordRedisError;
use crate::redis_cache_wiring::build::{RedisCacheRequest, RedisCacheWiring};
use betterlite_server_management::proxy_request_contracts::coordination_redis::CoordinationRedisParams;

pub const REDIS_CLUSTER_NODES: &str = "REDIS_CLUSTER_NODES";
const REDIS_SENTINEL_NODES: &str = "REDIS_SENTINEL_NODES";
const DEFAULT_TIMEOUT_SECS: f64 = 5.0;
pub(super) const CACHE_TIMEOUT: FloatOrText = FloatOrText::Value(DEFAULT_TIMEOUT_SECS);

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
    request
        .overrides
        .socket_timeout
        .get_or_insert(CACHE_TIMEOUT);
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
        let reads = ClientReads(probe, &answers);
        let mode = ClientMode::Coordination(kind);
        resolve_redis_kwargs(request.overrides.clone(), mode, &reads)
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

struct LiveRequest {
    request: RedisCacheRequest,
    references: References,
    secrets: LiveSecrets,
}

pub async fn build_usage_redis(
    params: &CoordinationRedisParams,
    wiring: &RedisCacheWiring,
    secrets: &LiveSecrets,
) -> Result<RedisCache, CoordRedisError> {
    let live = LiveRequest {
        request: usage_request(params, secrets).await?,
        references: Vec::new(),
        secrets: secrets.clone(),
    };
    let mut args = params.clone();
    args.extra
        .retain(|name, _| name != "namespace" && name != "redis_flush_size");
    Box::pin(connect(live, wiring, constructor_cache_key(&args)?)).await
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
    let (copy, inferred) = read_through_manager(secrets, inferred_request).await?;
    let (request, references) = inferred?;
    let live = LiveRequest {
        request,
        references,
        secrets: secrets.clone(),
    };
    let args = ENVIRONMENT_KWARGS.map(|key| copy.get(&format!("REDIS_{}", key.to_uppercase())));
    let key = constructor_cache_key(args.as_slice())?;
    Box::pin(connect(live, wiring, key)).await.map(Some)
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
