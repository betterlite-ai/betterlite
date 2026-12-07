use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use betterlite_config::sections::settings::JsonValue;
use betterlite_server_management::proxy_request_contracts::coordination_redis::CoordinationRedisParams;
use betterlite_server_ops::coord_redis_boot::env_refs::{EnvironmentSecrets, ResolveContext};
use betterlite_server_ops::coordination_redis_routes::settings::{
    CoordinationSettings, SettingsDecodeError, SettingsFailure, ValidationFailure,
};
use betterlite_server_ops::coordination_redis_settings::decode::{
    DecodeError, decode_coordination_settings,
};
use betterlite_server_ops::coordination_redis_settings::projection::{
    Redaction, merge_over_saved, redact, scrub_credentials,
};
use betterlite_server_ops::coordination_redis_settings::source::{
    CacheBackendKind, CoordinationRedisSource, coordination_redis_source,
};
use betterlite_server_ops::coordination_redis_settings::validate::{self, ValidationError};

// The route's settings port over B1652's helpers, with the case's saved block and environment standing in for the proxy's.
pub(crate) struct CaseSettings {
    pub(crate) current: Option<JsonValue>,
    pub(crate) environment: Arc<BTreeMap<String, String>>,
}

#[async_trait]
impl CoordinationSettings for CaseSettings {
    fn decode(&self, bytes: &[u8]) -> Result<JsonValue, SettingsDecodeError> {
        decode_coordination_settings(bytes).map_err(|error| match error {
            DecodeError::Bounded(_private_json) => SettingsDecodeError::InvalidJson,
            DecodeError::NotAnObject => SettingsDecodeError::NotAnObject,
            DecodeError::MissingSettings => SettingsDecodeError::MissingSettings,
            DecodeError::SettingsNotAnObject => SettingsDecodeError::SettingsNotAnObject,
        })
    }

    async fn current(&self) -> Result<Option<JsonValue>, SettingsFailure> {
        Ok(self.current.clone())
    }

    fn merge_over_saved(&self, incoming: &JsonValue, saved: Option<&JsonValue>) -> JsonValue {
        merge_over_saved(incoming, saved)
    }

    async fn validated_params(
        &self,
        settings: &JsonValue,
    ) -> Result<CoordinationRedisParams, ValidationFailure> {
        let secrets = EnvironmentSecrets;
        let context = ResolveContext {
            secrets: &secrets,
            env: self.environment.as_ref(),
        };
        match validate::validated_params(settings, &context).await {
            Ok(params) => Ok(params),
            Err(ValidationError::InvalidFields(fields)) => {
                Err(ValidationFailure::InvalidFields(fields.0))
            }
            Err(ValidationError::MissingTarget) => Err(ValidationFailure::MissingTarget),
            Err(ValidationError::Resolution(error)) => {
                Err(ValidationFailure::Resolution(error.to_string()))
            }
        }
    }

    fn values(&self, settings: Option<&JsonValue>) -> JsonValue {
        redact(settings, Redaction::Credentials)
    }

    fn fields(&self, _settings: Option<&JsonValue>) -> Vec<JsonValue> {
        Vec::new()
    }

    fn mask(&self, settings: Option<&JsonValue>) -> JsonValue {
        redact(settings, Redaction::Audit)
    }

    fn scrub(&self, message: &str, settings: &JsonValue) -> String {
        scrub_credentials(message, settings)
    }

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
        coordination_redis_source(settings, backend, environment).map(|source| match source {
            CoordinationRedisSource::CoordinationRedis => "coordination_redis",
            CoordinationRedisSource::CacheBackend => "cache_backend",
            CoordinationRedisSource::Environment => "environment",
        })
    }
}
