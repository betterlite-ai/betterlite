use crate::loader::{ConfigError, EnvironmentLookup};
use crate::sections::Section;
use betterlite_redis::redis_connection_settings::environment::EnvironmentLookup as RedisEnvironment;
use betterlite_redis::redis_connection_settings::model::settings::{ClientKind, RedisOverrides};
use betterlite_redis::redis_connection_settings::os_environ::resolve_overrides_os_environ;
use betterlite_redis::redis_connection_settings::resolve::resolve_redis_kwargs;
use secrecy::{ExposeSecret as _, SecretString};
use serde::Deserialize;
use std::collections::BTreeMap;
mod tests;

#[derive(Debug, Default, Deserialize)]
pub struct Raw {
    #[serde(default)]
    general_settings: General,
}
#[derive(Debug, Default, Deserialize)]
struct General {
    coordination_redis: Option<RedisOverrides>,
}
#[derive(Debug, Clone, Default)]
pub struct Settings {
    pub redis: Option<RedisOverrides>,
    pub environment: BTreeMap<String, SecretString>,
    pub required: bool,
}
impl RedisEnvironment for Settings {
    fn lookup(&self, name: &str) -> Option<String> {
        self.environment
            .get(name)
            .map(|value| value.expose_secret().to_owned())
    }
}
struct Lookup<'lookup, L>(&'lookup L);
impl<L: EnvironmentLookup> RedisEnvironment for Lookup<'_, L> {
    fn lookup(&self, name: &str) -> Option<String> {
        self.0.lookup(name)
    }
}
impl Section for Raw {
    type Settings = Settings;
    fn convert<L>(self, lookup: &L) -> Result<Settings, ConfigError>
    where
        L: EnvironmentLookup,
    {
        let environment = REDIS_ENV
            .iter()
            .filter_map(|name| {
                lookup
                    .lookup(name)
                    .filter(|text| !text.is_empty())
                    .map(|text| ((*name).to_owned(), SecretString::from(text)))
            })
            .collect();
        let mut settings = Settings {
            required: self.general_settings.coordination_redis.is_some(),
            redis: self
                .general_settings
                .coordination_redis
                .map(|overrides| resolve_overrides_os_environ(overrides, &Lookup(lookup)).0),
            environment,
        };
        if settings.redis.is_none() {
            settings.redis = inferred_redis(&settings);
        }
        Ok(settings)
    }
}
fn inferred_redis(settings: &Settings) -> Option<RedisOverrides> {
    if ![
        "REDIS_HOST",
        "REDIS_URL",
        "REDIS_CLUSTER_NODES",
        "REDIS_SENTINEL_NODES",
    ]
    .iter()
    .any(|name| settings.environment.contains_key(*name))
    {
        return None;
    }
    let overrides = RedisOverrides::default();
    match resolve_redis_kwargs(overrides.clone(), ClientKind::Async, settings) {
        Ok(_) => Some(overrides),
        Err(_) => {
            tracing::warn!("Invalid inferred Redis settings; login codes stay in memory");
            None
        }
    }
}
const REDIS_ENV: &[&str] = &[
    "REDIS_HOST",
    "REDIS_URL",
    "REDIS_PORT",
    "REDIS_DB",
    "REDIS_USERNAME",
    "REDIS_PASSWORD",
    "REDIS_SSL",
    "REDIS_SSL_PASSWORD",
    "REDIS_MAX_CONNECTIONS",
    "REDIS_SOCKET_TIMEOUT",
    "REDIS_SOCKET_CONNECT_TIMEOUT",
    "REDIS_SOCKET_KEEPALIVE",
    "REDIS_HEALTH_CHECK_INTERVAL",
    "REDIS_CLUSTER_NODES",
    "REDIS_SENTINEL_NODES",
    "REDIS_SENTINEL_PASSWORD",
    "REDIS_SERVICE_NAME",
    "REDIS_GCP_SERVICE_ACCOUNT",
    "REDIS_GCP_SSL_CA_CERTS",
    "REDIS_AZURE_REDIS_AD_TOKEN",
    "REDIS_AZURE_AD_TOKEN",
    "REDIS_AZURE_CLIENT_ID",
    "REDIS_AZURE_TENANT_ID",
    "REDIS_AZURE_CLIENT_SECRET",
    "REDIS_AWS_IAM_AUTH",
    "REDIS_AWS_IAM_SERVERLESS",
    "REDIS_AWS_IAM_USER_NAME",
    "REDIS_AWS_IAM_CACHE_NAME",
    "REDIS_AWS_IAM_REGION",
];
