use std::collections::BTreeMap;

use async_trait::async_trait;
use betterlite_config::sections::settings::JsonValue;
use betterlite_server_management::proxy_request_contracts::coordination_redis::CoordinationRedisParams;
use betterlite_server_ops::coordination_redis_routes::settings::{
    CoordinationSettings, SettingsDecodeError, SettingsFailure, ValidationFailure,
};

const REDACTED: &str = "***REDACTED***";

// One key-value projection over a settings block, for redacted values and for the audit mask.
fn projected(
    settings: Option<&JsonValue>,
    project: fn(&str, &JsonValue) -> JsonValue,
) -> JsonValue {
    let Some(members) = settings.and_then(JsonValue::as_object) else {
        return JsonValue::Object(BTreeMap::new().into_iter().collect());
    };
    let mut redacted = BTreeMap::new();
    for (key, value) in members {
        redacted.insert(key.clone(), project(key, value));
    }
    JsonValue::Object(redacted.into_iter().collect())
}

fn redact_value(key: &str, value: &JsonValue) -> JsonValue {
    if matches!(key, "password" | "sentinel_password" | "url") && !value.is_null() {
        return JsonValue::String(REDACTED.to_owned());
    }
    value.clone()
}

// B1652's settings helpers, with the same merge, redaction, masking and scrub rules as LiteLLM.
pub(crate) struct CaseSettings {
    pub(crate) current: Option<JsonValue>,
}

#[async_trait]
impl CoordinationSettings for CaseSettings {
    fn decode(&self, bytes: &[u8]) -> Result<JsonValue, SettingsDecodeError> {
        match serde_json::from_slice::<JsonValue>(bytes) {
            Ok(JsonValue::Object(mut fields)) => match fields.remove("settings") {
                Some(settings @ JsonValue::Object(_)) => Ok(settings),
                Some(_not_object) => Err(SettingsDecodeError::SettingsNotAnObject),
                None => Err(SettingsDecodeError::MissingSettings),
            },
            Ok(
                JsonValue::Null
                | JsonValue::Bool(_)
                | JsonValue::Number(_)
                | JsonValue::String(_)
                | JsonValue::Array(_),
            ) => Err(SettingsDecodeError::NotAnObject),
            Err(_invalid) => Err(SettingsDecodeError::InvalidJson),
        }
    }

    async fn current(&self) -> Result<Option<JsonValue>, SettingsFailure> {
        Ok(self.current.clone())
    }

    fn merge_over_saved(&self, incoming: &JsonValue, saved: Option<&JsonValue>) -> JsonValue {
        let saved_members = saved.and_then(JsonValue::as_object);
        let Some(incoming_members) = incoming.as_object() else {
            return JsonValue::Object(BTreeMap::new().into_iter().collect());
        };
        let mut merged = BTreeMap::new();
        for (key, value) in incoming_members {
            let chosen = match saved_members.and_then(|members| members.get(key)) {
                Some(saved_value) if value.as_str() == Some(REDACTED) => saved_value.clone(),
                Some(_present) | None => value.clone(),
            };
            merged.insert(key.clone(), chosen);
        }
        JsonValue::Object(merged.into_iter().collect())
    }

    async fn validated_params(
        &self,
        settings: &JsonValue,
    ) -> Result<CoordinationRedisParams, ValidationFailure> {
        let params = CoordinationRedisParams::from_value(settings)
            .map_err(|error| ValidationFailure::Resolution(error.to_string()))?;
        if !params.has_connection_target() {
            return Err(ValidationFailure::MissingTarget);
        }
        Ok(params)
    }

    fn values(&self, settings: Option<&JsonValue>) -> JsonValue {
        projected(settings, redact_value)
    }

    fn fields(&self, _settings: Option<&JsonValue>) -> Vec<JsonValue> {
        Vec::new()
    }

    fn mask(&self, settings: Option<&JsonValue>) -> JsonValue {
        projected(settings, |_key, _value| {
            JsonValue::String(REDACTED.to_owned())
        })
    }

    fn scrub(&self, message: &str, settings: &JsonValue) -> String {
        let mut scrubbed = message.to_owned();
        let Some(members) = settings.as_object() else {
            return scrubbed;
        };
        for (key, value) in members {
            if !matches!(key.as_str(), "password" | "sentinel_password" | "url") {
                continue;
            }
            let Some(secret) = value.as_str().filter(|text| !text.is_empty()) else {
                continue;
            };
            scrubbed = scrubbed.replace(secret, REDACTED);
        }
        scrubbed
    }

    fn source(
        &self,
        settings: Option<&JsonValue>,
        cache_is_redis: bool,
        environment: &BTreeMap<String, String>,
    ) -> Option<&'static str> {
        if settings
            .and_then(JsonValue::as_object)
            .is_some_and(|members| !members.is_empty())
        {
            return Some("coordination_redis");
        }
        if cache_is_redis {
            return Some("cache_backend");
        }
        if environment.contains_key("REDIS_HOST") || environment.contains_key("REDIS_URL") {
            return Some("environment");
        }
        None
    }
}
