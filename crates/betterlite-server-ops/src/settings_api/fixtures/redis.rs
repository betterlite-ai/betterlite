#![cfg(test)]

use super::ports::Ports;
#[cfg(feature = "testing")]
use super::{Fixture, settings};
#[cfg(feature = "testing")]
use crate::coordination_redis_routes::read::settings_response;
use crate::coordination_redis_routes::{
    audit::{AuditAdmission, CoordinationRedisAudit, CoordinationRedisAuditEntry},
    invalidation::GeneralSettingsInvalidation,
    probe::{DisposableRedis, DisposableRedisFactory, ProbeFailure},
    settings::{CoordinationSettings, SettingsDecodeError, SettingsFailure, ValidationFailure},
};
use async_trait::async_trait;
use betterlite_config::sections::settings::JsonValue;
use betterlite_secret_managers::secret_lookup::{SecretLookup, live::LiveSecrets};
use betterlite_server_management::proxy_request_contracts::coordination_redis::CoordinationRedisParams;
use std::collections::BTreeMap;
use std::sync::Arc;

// B1653 supplies a case map and implements only the probe's build method.
#[async_trait]
impl DisposableRedisFactory for Ports {
    async fn build(
        &self,
        _params: &CoordinationRedisParams,
    ) -> Result<Arc<dyn DisposableRedis>, ProbeFailure> {
        panic!("source discovery must not build a Redis client")
    }
}

#[test]
fn oracle_redis_source_uses_the_case_environment() {
    let ports = Ports::default();
    let env = BTreeMap::from([("REDIS_HOST".to_owned(), "redis.test".to_owned())]);
    assert!(ports.fixture_secrets().is_none());
    assert_eq!(ports.source(None, false, &BTreeMap::new()), None);
    assert_eq!(ports.source(None, false, &env), Some("environment"));
    assert_eq!(ports.source(None, true, &env), Some("cache_backend"));
}

#[cfg(feature = "testing")]
#[tokio::test]
async fn only_the_oracle_probe_falls_back_to_the_case_map() {
    let mut state = settings(&Arc::new(Fixture::default())).coordination;
    state.environment = Arc::new(BTreeMap::from([(
        "REDIS_HOST".to_owned(),
        "oracle.test".to_owned(),
    )]));
    assert_eq!(settings_response(&state).await.unwrap().source, None);
    state.probe = Arc::new(Ports::default());
    assert_eq!(
        settings_response(&state).await.unwrap().source,
        Some("environment")
    );
}

#[tokio::test]
async fn offline_redis_source_uses_the_supplied_environment() {
    let ports = Ports::default();
    let secrets = LiveSecrets {
        lookup: Arc::new(SecretLookup::environment_only()),
        environment: Arc::default(),
    };
    assert_eq!(
        ports.live_source(None, false, &secrets).await.unwrap(),
        None
    );
    secrets
        .environment
        .lock()
        .await
        .insert("REDIS_HOST".to_owned(), "redis.test".to_owned());
    assert_eq!(
        ports.live_source(None, false, &secrets).await.unwrap(),
        Some("environment")
    );
    assert_eq!(
        ports.live_source(None, true, &secrets).await.unwrap(),
        Some("cache_backend")
    );
}

#[async_trait]
impl CoordinationSettings for Ports {
    fn decode(&self, _bytes: &[u8]) -> Result<JsonValue, SettingsDecodeError> {
        Err(SettingsDecodeError::InvalidJson)
    }
    async fn current(&self) -> Result<Option<JsonValue>, SettingsFailure> {
        Ok(None)
    }
    fn merge_over_saved(&self, incoming: &JsonValue, _saved: Option<&JsonValue>) -> JsonValue {
        incoming.clone()
    }
    async fn validated_params(
        &self,
        _settings: &JsonValue,
    ) -> Result<CoordinationRedisParams, ValidationFailure> {
        Err(ValidationFailure::MissingTarget)
    }
    fn values(&self, _settings: Option<&JsonValue>) -> JsonValue {
        JsonValue::Null
    }
    fn fields(&self, _settings: Option<&JsonValue>) -> Vec<JsonValue> {
        Vec::new()
    }
    fn mask(&self, _settings: Option<&JsonValue>) -> JsonValue {
        JsonValue::Null
    }
    fn scrub(&self, message: &str, _settings: &JsonValue) -> String {
        message.to_owned()
    }
}
#[async_trait]
impl GeneralSettingsInvalidation for Ports {
    async fn invalidate(&self) -> Result<(), SettingsFailure> {
        Ok(())
    }
}
pub(super) struct OfflineProbe(pub(super) LiveSecrets);

#[async_trait]
impl DisposableRedisFactory for OfflineProbe {
    #[cfg(feature = "testing")]
    fn fixture_secrets(&self) -> Option<&LiveSecrets> {
        Some(&self.0)
    }

    async fn build(
        &self,
        _params: &CoordinationRedisParams,
    ) -> Result<Arc<dyn DisposableRedis>, ProbeFailure> {
        Err(ProbeFailure {
            message: "unused".to_owned(),
        })
    }
}
impl CoordinationRedisAudit for Ports {
    fn enabled(&self) -> bool {
        false
    }
    fn submit(&self, _entry: CoordinationRedisAuditEntry) -> AuditAdmission {
        AuditAdmission::Disabled
    }
}
