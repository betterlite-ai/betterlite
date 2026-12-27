use std::collections::BTreeMap;
use std::sync::Arc;
use tokio::sync::Mutex;

use async_trait::async_trait;
use betterlite_cache::configuration::cache::Backend;
use betterlite_config::sections::settings::JsonValue;
use betterlite_db::database_replica::availability::Availability;
use betterlite_secret_managers::secret_lookup::SecretLookup;
use betterlite_server_management::proxy_request_contracts::coordination_redis::CoordinationRedisParams;
use betterlite_server_mcp::proxy_config_state::state::ProxyConfigState;
use betterlite_server_ops::coord_redis_boot::env_refs::ResolveContext;
use betterlite_server_ops::coordination_redis_routes::{
    audit::CoordinationRedisAudit,
    database::{DatabaseGeneralSettings, GeneralSettingsRows},
    invalidation::ConfigParamInvalidation,
    probe::UsageRedisProbe,
    settings::{CoordinationSettings, SettingsDecodeError, SettingsFailure, ValidationFailure},
    state::CoordinationRedisRoutesState,
};
use betterlite_server_ops::coordination_redis_settings::{
    catalog::fields,
    decode::{DecodeError, decode_coordination_settings},
    projection::{Redaction, merge_over_saved, redact, scrub_credentials},
    source::{CacheBackendKind, CoordinationRedisSource, coordination_redis_source},
    store::{DatabaseGeneralSettingsStore, GeneralSettingsStore, current_settings},
    validate::{ValidationError, validated_params},
};

use super::super::ConfigCacheInvalidator;
use crate::shared_ports::cache::ResponseCacheSlot;
use crate::state::shared::Shared;

pub(super) fn coordination(
    shared: &Shared,
    audit: Arc<dyn CoordinationRedisAudit>,
) -> CoordinationRedisRoutesState {
    let environment = Arc::new(shared.environment.clone());
    let settings = Settings {
        cache: Arc::clone(&shared.response_cache),
        config: Arc::clone(&shared.config_sync.live_config),
        store: shared
            .db
            .as_ref()
            .map(|store| DatabaseGeneralSettingsStore {
                store: Arc::clone(store),
                availability: Availability::default(),
            }),
        secrets: Arc::clone(&shared.secrets),
        environment: Arc::clone(&environment),
    };
    let database = shared
        .routed_db
        .clone()
        .map(|stores| -> Arc<dyn GeneralSettingsRows> {
            Arc::new(DatabaseGeneralSettings { stores })
        });
    CoordinationRedisRoutesState {
        settings: Arc::new(settings),
        database,
        invalidation: Arc::new(ConfigParamInvalidation {
            invalidator: Arc::new(ConfigCacheInvalidator::from(shared)),
        }),
        probe: Arc::new(UsageRedisProbe {
            wiring: Arc::clone(&shared.cache_reinit.env.wiring),
            environment: Arc::clone(&environment),
        }),
        audit,
        config: Arc::clone(&shared.proxy_config),
        cache_is_redis: false,
        environment,
    }
}

struct Settings {
    cache: Arc<ResponseCacheSlot>,
    config: Arc<Mutex<ProxyConfigState>>,
    store: Option<DatabaseGeneralSettingsStore>,
    secrets: Arc<SecretLookup>,
    environment: Arc<BTreeMap<String, String>>,
}

#[async_trait]
impl CoordinationSettings for Settings {
    async fn storage_enabled(&self, _config: &ProxyConfigState) -> bool {
        self.config.lock().await.store_model_in_db_enabled()
    }

    fn decode(&self, bytes: &[u8]) -> Result<JsonValue, SettingsDecodeError> {
        decode_coordination_settings(bytes).map_err(|error| match error {
            DecodeError::Bounded(_) => SettingsDecodeError::InvalidJson,
            DecodeError::NotAnObject => SettingsDecodeError::NotAnObject,
            DecodeError::MissingSettings => SettingsDecodeError::MissingSettings,
            DecodeError::SettingsNotAnObject => SettingsDecodeError::SettingsNotAnObject,
        })
    }

    async fn current(&self) -> Result<Option<JsonValue>, SettingsFailure> {
        let config = JsonValue::Object(self.config.lock().await.snapshot().into_iter().collect());
        let store = self
            .store
            .as_ref()
            .map(|db| -> &dyn GeneralSettingsStore { db });
        current_settings(store, &config)
            .await
            .map_err(|error| SettingsFailure::Database(error.to_string()))
    }

    fn merge_over_saved(&self, incoming: &JsonValue, saved: Option<&JsonValue>) -> JsonValue {
        merge_over_saved(incoming, saved)
    }

    async fn validated_params(
        &self,
        settings: &JsonValue,
    ) -> Result<CoordinationRedisParams, ValidationFailure> {
        let context = ResolveContext {
            secrets: &self.secrets,
            env: &self.environment,
        };
        validated_params(settings, &context)
            .await
            .map_err(|error| match error {
                ValidationError::InvalidFields(fields) => {
                    ValidationFailure::InvalidFields(fields.0)
                }
                ValidationError::MissingTarget => ValidationFailure::MissingTarget,
                ValidationError::Resolution(source) => {
                    ValidationFailure::Resolution(source.to_string())
                }
            })
    }

    fn values(&self, settings: Option<&JsonValue>) -> JsonValue {
        redact(settings, Redaction::Credentials)
    }

    fn fields(&self, settings: Option<&JsonValue>) -> Vec<JsonValue> {
        fields(settings)
            .iter()
            .filter_map(|field| serde_json::to_value(field).ok())
            .collect()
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
        _cache_is_redis: bool,
        environment: &BTreeMap<String, String>,
    ) -> Option<&'static str> {
        let backend = if self
            .cache
            .get()
            .is_some_and(|cache| matches!(cache.backend, Backend::Redis(_)))
        {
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
