use std::borrow::Cow;
#[cfg(any(test, feature = "testing"))]
use std::{collections::BTreeMap, sync::Arc};

use betterlite_config::sections::settings::JsonValue;
use betterlite_redis::redis_cache::error::RedisCacheError;
use betterlite_redis::redis_client_reuse::transport::RedisCacheFamily;
use betterlite_redis::redis_connection_settings::coercion::coerce_number;
use betterlite_redis::redis_connection_settings::environment::EnvironmentLookup as _;
use betterlite_redis::redis_connection_settings::error::RedisSettingsError;
use betterlite_redis::redis_connection_settings::model::nodes::{
    ClusterNodeConfig, ClusterNodeInput, StartupNodesInput,
};
use betterlite_redis::redis_connection_settings::model::scalars::FloatOrText;
use betterlite_redis::redis_connection_settings::model::settings::{
    RedisConnectionSettings, RedisOverrides,
};
use betterlite_redis::redis_connection_settings::secret_reads::{ENVIRONMENT_KWARGS, ReadProbe};
use betterlite_redis::redis_live_client::LiveClientError;
#[cfg(any(test, feature = "testing"))]
use betterlite_secret_managers::secret_lookup::SecretLookup;
use betterlite_secret_managers::secret_lookup::SecretValue;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use redis::{ConnectionAddr, IntoConnectionInfo as _};
use secrecy::{ExposeSecret as _, SecretString};
use serde::de::Error as _;
#[cfg(any(test, feature = "testing"))]
use tokio::sync::Mutex;

use super::build::{CACHE_TIMEOUT, REDIS_CLUSTER_NODES, env_family};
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

    async fn credential(
        self,
        value: Option<JsonValue>,
        field: &str,
        secrets: &LiveSecrets,
    ) -> Result<Option<SecretString>, CoordRedisError> {
        let Some(raw) = value else {
            return Ok(None);
        };
        let invalid = |message: &str| {
            CoordRedisError::Params(ContractError::from(serde_json::Error::custom(format!(
                "{field}: {message}"
            ))))
        };
        let Some(name) = raw
            .as_str()
            .filter(|text| text.starts_with(OS_ENVIRON_PREFIX))
        else {
            return serde_json::from_value(raw).map_err(|source| invalid(&source.to_string()));
        };
        match self.read(secrets, name).await? {
            None => Ok(None),
            Some(SecretValue::Text(secret)) => Ok(Some(secret)),
            Some(SecretValue::Bool(_)) => Err(invalid("expected a string")),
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
        let JsonValue::Object(mut fields) = self.value.clone() else {
            return Err(CoordRedisError::NotMapping);
        };
        let mut credential =
            |field: &'static str| reads.credential(fields.remove(field), field, secrets);
        let password = credential("password").await?;
        let url = credential("url").await?;
        let sentinel_password = credential("sentinel_password").await?;
        for (field, value) in &mut fields {
            let Some(name) = value
                .as_str()
                .filter(|text| text.starts_with(OS_ENVIRON_PREFIX))
            else {
                continue;
            };
            *value = match reads.read(secrets, name).await? {
                None => JsonValue::Null,
                Some(SecretValue::Bool(flag)) => JsonValue::Bool(flag),
                Some(SecretValue::Text(text)) => typed_text(field, name, text.expose_secret())?,
            };
        }
        let mut params = CoordinationRedisParams::from_value(&JsonValue::Object(fields))?;
        params.password = password;
        params.url = url;
        params.sentinel_password = sentinel_password;
        Ok(params)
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
            Ok(JsonValue::from(port))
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
pub(super) fn inferred_request(
    probe: &ReadProbe<'_>,
) -> Result<(RedisCacheRequest, References), CoordRedisError> {
    let family = env_family(probe)?;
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
    let request = RedisCacheRequest {
        overrides,
        family,
        namespace: None,
        redis_flush_size: None,
    };
    Ok((request, references))
}

pub(super) async fn recheck_cluster(
    settings: &mut RedisConnectionSettings,
    secrets: &LiveSecrets,
) -> Result<(), CoordRedisError> {
    let Some(nodes) = &mut settings.startup_nodes else {
        return Ok(());
    };
    if let Some(text) = redis_text(secrets, REDIS_CLUSTER_NODES).await? {
        let replacement = serde_json::from_str::<Vec<ClusterNodeInput>>(&text)
            .map_err(|source| RedisSettingsError::InvalidClusterNodesJson { source })?;
        nodes.clear();
        for input in replacement {
            let port = coerce_number("REDIS_PORT", Some(input.port))?
                .ok_or(CoordRedisError::MissingTarget)?;
            nodes.push(ClusterNodeConfig {
                host: input.host,
                port,
            });
        }
    }
    if let Some(url) = settings.url.take() {
        return append_url(settings, &url);
    }
    if nodes.is_empty() {
        return Err(CoordRedisError::MissingTarget);
    }
    Ok(())
}

fn append_url(
    settings: &mut RedisConnectionSettings,
    url: &SecretString,
) -> Result<(), CoordRedisError> {
    let info = url
        .expose_secret()
        .into_connection_info()
        .map_err(LiveClientError::from)
        .map_err(RedisCacheError::from)?;
    let auth = info.redis_settings();
    if auth.db() != 0 {
        return Err(CoordRedisError::MissingTarget);
    }
    let (ConnectionAddr::Tcp(host, port) | ConnectionAddr::TcpTls { host, port, .. }) = info.addr()
    else {
        return Err(CoordRedisError::MissingTarget);
    };
    if matches!(info.addr(), ConnectionAddr::TcpTls { .. }) {
        settings.ssl = Some(true);
    }
    settings
        .startup_nodes
        .get_or_insert_default()
        .push(ClusterNodeConfig {
            host: host.clone(),
            port: i64::from(*port),
        });
    if let Some(name) = auth.username() {
        settings.username = Some(name.to_owned());
    }
    if let Some(password) = auth.password() {
        settings.password = Some(SecretString::from(password));
    }
    Ok(())
}
