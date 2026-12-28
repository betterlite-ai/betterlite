use std::sync::Arc;

use async_trait::async_trait;
use betterlite_cache::configuration::cache::Backend;
use betterlite_config::sections::settings::JsonValue;
use betterlite_db::database_replica::availability::Availability;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use betterlite_server_management::proxy_request_contracts::coordination_redis::CoordinationRedisParams;
use betterlite_server_ops::coordination_redis_routes::{
    database::{DatabaseGeneralSettings, GeneralSettingsRows},
    invalidation::ConfigParamInvalidation,
    probe::UsageRedisProbe,
    settings::{
        CoordinationSettings, LiveSettings, SettingsDecodeError, SettingsFailure, ValidationFailure,
    },
    state::CoordinationRedisRoutesState,
};
use betterlite_server_ops::coordination_redis_settings::{
    catalog::fields,
    decode::{DecodeError, decode_coordination_settings},
    projection::{Redaction, merge_over_saved, redact, scrub_credentials},
    source::{CacheBackendKind, CoordinationRedisSource, live_source},
    store::{DatabaseGeneralSettingsStore, GeneralSettingsStore, current_settings},
    validate::{ValidationError, validated_params},
};

use super::super::ConfigCacheInvalidator;
use crate::state::{audit_sink::Parts, shared::Shared};

pub(super) fn coordination(shared: &Arc<Shared>) -> CoordinationRedisRoutesState {
    let db = shared.db.as_ref();
    let store = db.map(|database| DatabaseGeneralSettingsStore {
        store: Arc::clone(database),
        availability: Availability::default(),
    });
    let routed = shared.routed_db.clone();
    let database = routed.map(|stores| -> Arc<dyn GeneralSettingsRows> {
        Arc::new(DatabaseGeneralSettings { stores })
    });
    CoordinationRedisRoutesState {
        settings: Arc::new(Settings {
            shared: Arc::clone(shared),
            store,
        }),
        database,
        invalidation: Arc::new(ConfigParamInvalidation {
            invalidator: Arc::new(ConfigCacheInvalidator::from(shared.as_ref())),
        }),
        probe: Arc::new(UsageRedisProbe {
            wiring: Arc::clone(&shared.cache_reinit.env.wiring),
            secrets: shared.live_secrets.clone(),
        }),
        audit: Arc::<Parts>::clone(&shared.audit),
        config: Arc::clone(&shared.proxy_config),
        cache_is_redis: false,
        environment: Arc::default(),
    }
}

struct Settings {
    shared: Arc<Shared>,
    store: Option<DatabaseGeneralSettingsStore>,
}

#[async_trait]
impl CoordinationSettings for Settings {
    fn live(&self) -> Option<LiveSettings<'_>> {
        Some(LiveSettings {
            config: &self.shared.config_sync.live_config,
        })
    }

    fn secrets(&self) -> Option<&LiveSecrets> {
        Some(&self.shared.live_secrets)
    }

    async fn live_source(
        &self,
        settings: Option<&JsonValue>,
        _cache_is_redis: bool,
        secrets: &LiveSecrets,
    ) -> Result<Option<&'static str>, SettingsFailure> {
        let response = self.shared.response_cache.get();
        let backend = if response.is_some_and(|cache| matches!(cache.backend, Backend::Redis(_))) {
            CacheBackendKind::Redis
        } else {
            CacheBackendKind::Other
        };
        let source = live_source(settings, backend, secrets)
            .await
            .map_err(|error| SettingsFailure::Secret(error.to_string()))?;
        Ok(source.map(CoordinationRedisSource::as_str))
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
        let values = self.shared.config_sync.live_config.lock().await.snapshot();
        let config = JsonValue::Object(values.into_iter().collect());
        let rows = self.store.as_ref();
        let store = rows.map(|db| -> &dyn GeneralSettingsStore { db });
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
        let resolved = validated_params(settings, &self.shared.live_secrets).await;
        resolved.map_err(|error| match error {
            ValidationError::InvalidFields(fields) => ValidationFailure::InvalidFields(fields.0),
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
}
