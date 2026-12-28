use std::borrow::Cow;
#[cfg(any(test, feature = "testing"))]
use std::collections::BTreeMap;
#[cfg(any(test, feature = "testing"))]
use std::sync::Arc;

use betterlite_config::sections::settings::JsonValue;
use betterlite_redis::redis_client_reuse::transport::RedisCacheFamily;
use betterlite_redis::redis_connection_settings::environment::EnvironmentLookup as _;
use betterlite_redis::redis_connection_settings::model::nodes::StartupNodesInput;
use betterlite_redis::redis_connection_settings::model::scalars::FloatOrText;
use betterlite_redis::redis_connection_settings::model::settings::{
    ClientKind, RedisConnectionSettings, RedisOverrides,
};
use betterlite_redis::redis_connection_settings::resolve::resolve_redis_kwargs;
use betterlite_redis::redis_connection_settings::secret_reads::{ENVIRONMENT_KWARGS, ReadProbe};
#[cfg(any(test, feature = "testing"))]
use betterlite_secret_managers::secret_lookup::SecretLookup;
use betterlite_secret_managers::secret_lookup::SecretValue;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use secrecy::{ExposeSecret as _, SecretString};
use serde::de::Error as _;
#[cfg(any(test, feature = "testing"))]
use tokio::sync::Mutex;

use super::build::{CACHE_TIMEOUT, ClientEnvironment, REDIS_CLUSTER_NODES};
use super::error::CoordRedisError;
use super::settings::CoordinationRedisBlock;
use crate::redis_cache_wiring::build::RedisCacheRequest;
use betterlite_server_management::proxy_request_contracts::ContractError;
use betterlite_server_management::proxy_request_contracts::coordination_redis::CoordinationRedisParams;

const OS_ENVIRON_PREFIX: &str = "os.environ/";

#[derive(Clone, Copy)]
pub enum ReferenceRead {
    Secret,
    SecretStr,
}

impl ReferenceRead {
    async fn read(
        self,
        secrets: &LiveSecrets,
        name: &str,
    ) -> Result<Option<SecretValue>, CoordRedisError> {
        match self {
            Self::Secret => Ok(secrets.secret(name).await?),
            Self::SecretStr => Ok(secrets.secret_str(name).await?.map(SecretValue::Text)),
        }
    }
}

// B1653 and B8377 supply a case environment. Only these test inputs need an owned lookup.
pub trait ReferenceSource: Sync {
    fn live(&self) -> Cow<'_, LiveSecrets>;
}

impl ReferenceSource for LiveSecrets {
    fn live(&self) -> Cow<'_, LiveSecrets> {
        Cow::Borrowed(self)
    }
}

#[cfg(any(test, feature = "testing"))]
pub struct EnvironmentSecrets;

#[cfg(any(test, feature = "testing"))]
pub struct ResolveContext<'case> {
    pub secrets: &'case EnvironmentSecrets,
    pub env: &'case BTreeMap<String, String>,
}

#[cfg(any(test, feature = "testing"))]
impl ReferenceSource for ResolveContext<'_> {
    fn live(&self) -> Cow<'_, LiveSecrets> {
        Cow::Owned(LiveSecrets {
            lookup: Arc::new(SecretLookup::environment_only()),
            environment: Arc::new(Mutex::new(self.env.clone())),
        })
    }
}

#[cfg(any(test, feature = "testing"))]
pub async fn resolve_params(
    block: &CoordinationRedisBlock,
    context: &ResolveContext<'_>,
) -> Result<CoordinationRedisParams, CoordRedisError> {
    block
        .resolve_params(&context.live(), ReferenceRead::Secret)
        .await
}

impl CoordinationRedisBlock {
    // A credential moves straight into its SecretString field, so no JSON value holds one.
    pub async fn resolve_params(
        &self,
        secrets: &LiveSecrets,
        reads: ReferenceRead,
    ) -> Result<CoordinationRedisParams, CoordRedisError> {
        if !self.value.is_object() {
            return Err(CoordRedisError::NotMapping);
        }
        let mut resolved = self.value.clone();
        let password = take_secret(&mut resolved, "password", secrets, reads).await?;
        let url = take_secret(&mut resolved, "url", secrets, reads).await?;
        let sentinel_password =
            take_secret(&mut resolved, "sentinel_password", secrets, reads).await?;
        resolve_refs(&mut resolved, secrets, reads).await?;
        let mut params = CoordinationRedisParams::from_value(&resolved)?;
        params.password = password;
        params.url = url;
        params.sentinel_password = sentinel_password;
        Ok(params)
    }
}

// The three fields litellm declares as a secret: their resolved text never becomes an ordinary JSON string.
async fn take_secret(
    block: &mut JsonValue,
    name: &str,
    secrets: &LiveSecrets,
    reads: ReferenceRead,
) -> Result<Option<SecretString>, CoordRedisError> {
    let JsonValue::Object(fields) = block else {
        return Ok(None);
    };
    let Some(value) = fields.remove(name) else {
        return Ok(None);
    };
    let JsonValue::String(text) = &value else {
        return secret_value(name, &value);
    };
    if !text.starts_with(OS_ENVIRON_PREFIX) {
        return secret_value(name, &value);
    }
    match reads.read(secrets, text).await? {
        None => Ok(None),
        Some(SecretValue::Text(secret)) => Ok(Some(secret)),
        Some(SecretValue::Bool(_)) => Err(not_text_source(name, "expected a string")),
    }
}

fn secret_value(name: &str, value: &JsonValue) -> Result<Option<SecretString>, CoordRedisError> {
    serde_json::from_value(value.clone())
        .map_err(|source| not_text_source(name, &source.to_string()))
}

fn not_text_source(name: &str, message: &str) -> CoordRedisError {
    CoordRedisError::Params(ContractError::from(serde_json::Error::custom(format!(
        "{name}: {message}"
    ))))
}

// A value without an "os.environ/" prefix is left alone, even when it looks like a reference.
async fn resolve_refs(
    block: &mut JsonValue,
    secrets: &LiveSecrets,
    reads: ReferenceRead,
) -> Result<(), CoordRedisError> {
    let JsonValue::Object(fields) = block else {
        return Ok(());
    };
    let mut changes = Vec::new();
    for (field, value) in fields.iter() {
        let JsonValue::String(reference) = value else {
            continue;
        };
        if !reference.starts_with(OS_ENVIRON_PREFIX) {
            continue;
        }
        let secret = reads.read(secrets, reference).await?;
        changes.push((field.clone(), reference_value(field, reference, secret)?));
    }
    for (field, value) in changes {
        fields.insert(field, value);
    }
    Ok(())
}

fn reference_value(
    field: &str,
    reference: &str,
    secret: Option<SecretValue>,
) -> Result<JsonValue, CoordRedisError> {
    match secret {
        None => Ok(JsonValue::Null),
        Some(SecretValue::Bool(flag)) => Ok(JsonValue::Bool(flag)),
        Some(SecretValue::Text(text)) => typed_text(field, reference, text.expose_secret()),
    }
}

// get_secret returns text for anything but "true"/"false", so the model's own field type decides the rest.
fn typed_text(field: &str, reference: &str, text: &str) -> Result<JsonValue, CoordRedisError> {
    let name = reference
        .strip_prefix(OS_ENVIRON_PREFIX)
        .unwrap_or(reference);
    match field {
        "port" => {
            let port = betterlite_env::number::<i64>(name, text)?;
            Ok(port.map_or(JsonValue::Null, |value| {
                JsonValue::Number(serde_json::Number::from(value))
            }))
        }
        "ssl" | "aws_iam_auth" | "aws_iam_serverless" => {
            let flag = betterlite_env::flag(name, text)?;
            Ok(flag.map_or(JsonValue::Null, JsonValue::Bool))
        }
        _ => Ok(JsonValue::String(text.to_owned())),
    }
}

pub(super) type References = Vec<(String, String)>;

pub(super) async fn redis_text(
    secrets: &LiveSecrets,
    name: &str,
) -> Result<Option<String>, CoordRedisError> {
    Ok(secrets.secret(name).await?.map(|answer| match answer {
        SecretValue::Text(value) => value.expose_secret().to_owned(),
        SecretValue::Bool(flag) => flag.to_string(),
    }))
}

// RedisCache adds its named arguments before **kwargs, preserving that order for reference lookups.
pub(super) fn inferred_overrides(
    probe: &ReadProbe<'_>,
    family: RedisCacheFamily,
) -> Result<(RedisOverrides, References), CoordRedisError> {
    let named = ["host", "port", "password", "socket_timeout"];
    let rest = ENVIRONMENT_KWARGS
        .into_iter()
        .filter(|key| !named.contains(key));
    let mut references = Vec::new();
    let fields = named
        .into_iter()
        .chain(rest)
        .filter_map(|key| {
            let name = format!("REDIS_{}", key.to_uppercase());
            let mut value = probe.lookup(&name)?;
            // Each override reads its own answer, even when its source is another Redis field.
            if value.starts_with(OS_ENVIRON_PREFIX) {
                references.push((name.clone(), value));
                value = format!("{OS_ENVIRON_PREFIX}{name}");
            }
            Some((key.to_owned(), JsonValue::String(value)))
        })
        .collect();
    let mut overrides = serde_json::from_value::<RedisOverrides>(JsonValue::Object(fields))
        .map_err(|source| CoordRedisError::Overrides { source })?;
    if matches!(&overrides.socket_timeout, Some(FloatOrText::Text(text)) if text.trim().is_empty())
    {
        overrides.socket_timeout = None;
    }
    overrides.socket_timeout.get_or_insert(CACHE_TIMEOUT);
    if family == RedisCacheFamily::Cluster {
        overrides.startup_nodes = probe
            .lookup(REDIS_CLUSTER_NODES)
            .map(StartupNodesInput::Text);
    }
    Ok((overrides, references))
}

// init_redis_cluster asks again after the client settings resolve, independently of the replay probe.
pub(super) async fn recheck_cluster(
    request: &RedisCacheRequest,
    client: &mut ClientEnvironment,
    secrets: &LiveSecrets,
) -> Result<Option<RedisConnectionSettings>, CoordRedisError> {
    let Some(selected) = &client.settings.startup_nodes else {
        return Ok(None);
    };
    let Some(text) = redis_text(secrets, REDIS_CLUSTER_NODES).await? else {
        client.copy.remove(REDIS_CLUSTER_NODES);
        if selected.is_empty() {
            return Err(CoordRedisError::MissingTarget);
        }
        return Ok(Some(client.settings.clone()));
    };
    let nodes = serde_json::from_str::<Vec<_>>(&text).map_err(|source| {
        if source.is_data() {
            CoordRedisError::ClusterNodeType
        } else {
            CoordRedisError::ClusterNodes { source }
        }
    })?;
    if nodes.is_empty() {
        return Err(CoordRedisError::MissingTarget);
    }
    client.copy.insert(REDIS_CLUSTER_NODES.to_owned(), text);
    let mut refreshed = request.overrides.clone();
    refreshed.startup_nodes = Some(StartupNodesInput::Value(nodes));
    Ok(Some(resolve_redis_kwargs(
        refreshed,
        ClientKind::Sync,
        &client.copy,
    )?))
}
