#[cfg(any(test, feature = "testing"))]
use std::collections::BTreeMap;

#[cfg(any(test, feature = "testing"))]
use crate::coordination_redis_settings::source::coordination_redis_source;
use crate::coordination_redis_settings::source::{
    CacheBackendKind, CoordinationRedisSource, live_source,
};
use async_trait::async_trait;
use betterlite_config::sections::settings::JsonValue;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use betterlite_server_management::proxy_request_contracts::coordination_redis::CoordinationRedisParams;
use betterlite_server_mcp::proxy_config_state::state::ProxyConfigState;
use thiserror::Error;
use tokio::sync::Mutex;

// LiteLLM's LiteLLM_Config row and the block the coordination Redis settings live under.
pub const GENERAL_SETTINGS_PARAM: &str = "general_settings";

pub const COORDINATION_REDIS_KEY: &str = "coordination_redis";

// B1652's byte decoder, narrowed to the failures the route's 422 body names.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum SettingsDecodeError {
    #[error("the coordination Redis document is not valid JSON")]
    InvalidJson,
    #[error("the coordination Redis document is not a JSON object")]
    NotAnObject,
    #[error("missing field `settings`")]
    MissingSettings,
    #[error("`settings` must be a JSON object")]
    SettingsNotAnObject,
}

// B1652's _validated_params: a caller mistake is a 400, a resolution failure stays a server error.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum ValidationFailure {
    #[error("Invalid coordination_redis settings for fields: {0}")]
    InvalidFields(String),
    #[error(
        "coordination_redis needs a connection target: set one of host, url, startup_nodes, or sentinel_nodes"
    )]
    MissingTarget,
    #[error("{0}")]
    Resolution(String),
}

// A settings read that the route answers with its unhandled 500.
#[derive(Clone, Debug, Error, PartialEq, Eq)]
pub enum SettingsFailure {
    #[error("the general_settings row is not a JSON object")]
    NotAnObject,
    #[error("{0}")]
    Database(String),
    #[error("{0}")]
    Secret(String),
}

pub struct LiveSettings<'view> {
    pub config: &'view Mutex<ProxyConfigState>,
    pub backend: CacheBackendKind,
}

// Every settings helper the route reads from B1652, so this crate never reimplements its semantics.
#[async_trait]
pub trait CoordinationSettings: Send + Sync {
    fn live(&self) -> Option<LiveSettings<'_>> {
        None
    }

    fn secrets(&self) -> Option<&LiveSecrets> {
        None
    }

    fn decode(&self, bytes: &[u8]) -> Result<JsonValue, SettingsDecodeError>;

    async fn current(&self) -> Result<Option<JsonValue>, SettingsFailure>;

    fn merge_over_saved(&self, incoming: &JsonValue, saved: Option<&JsonValue>) -> JsonValue;

    async fn validated_params(
        &self,
        settings: &JsonValue,
    ) -> Result<CoordinationRedisParams, ValidationFailure>;

    fn values(&self, settings: Option<&JsonValue>) -> JsonValue;

    fn fields(&self, settings: Option<&JsonValue>) -> Vec<JsonValue>;

    fn mask(&self, settings: Option<&JsonValue>) -> JsonValue;

    fn scrub(&self, message: &str, settings: &JsonValue) -> String;

    async fn live_source(
        &self,
        settings: Option<&JsonValue>,
        cache_is_redis: bool,
        secrets: &LiveSecrets,
    ) -> Result<Option<&'static str>, SettingsFailure> {
        let backend = match self.live() {
            Some(current) => current.backend,
            None if cache_is_redis => CacheBackendKind::Redis,
            None => CacheBackendKind::Other,
        };
        let source = live_source(settings, backend, secrets)
            .await
            .map_err(|error| SettingsFailure::Secret(error.to_string()))?;
        Ok(source.map(CoordinationRedisSource::as_str))
    }

    // The B1653 oracle fixture still implements the map-based port.
    #[cfg(any(test, feature = "testing"))]
    fn source(
        &self,
        settings: Option<&JsonValue>,
        cache_is_redis: bool,
        environment: &BTreeMap<String, String>,
    ) -> Option<&'static str> {
        let backend = if cache_is_redis {
            CacheBackendKind::Redis
        } else {
            CacheBackendKind::Other
        };
        coordination_redis_source(settings, backend, environment)
            .map(CoordinationRedisSource::as_str)
    }
}
