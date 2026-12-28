#![cfg(test)]

use super::ports::Ports;
use crate::coordination_redis_routes::{
    audit::{AuditAdmission, CoordinationRedisAudit, CoordinationRedisAuditEntry},
    invalidation::GeneralSettingsInvalidation,
    probe::{DisposableRedis, DisposableRedisFactory, ProbeFailure},
    settings::{CoordinationSettings, SettingsDecodeError, SettingsFailure, ValidationFailure},
};
use async_trait::async_trait;
use betterlite_config::sections::settings::JsonValue;
use betterlite_server_management::proxy_request_contracts::coordination_redis::CoordinationRedisParams;
use std::{collections::BTreeMap, sync::Arc};

#[test]
fn offline_redis_source_uses_the_supplied_environment() {
    let ports = Ports::default();
    let env = BTreeMap::from([("REDIS_HOST".to_owned(), "redis.test".to_owned())]);
    assert!(ports.secrets().is_none());
    assert_eq!(ports.source(None, false, &BTreeMap::new()), None);
    assert_eq!(ports.source(None, false, &env), Some("environment"));
    assert_eq!(ports.source(None, true, &env), Some("cache_backend"));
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
#[async_trait]
impl DisposableRedisFactory for Ports {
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
