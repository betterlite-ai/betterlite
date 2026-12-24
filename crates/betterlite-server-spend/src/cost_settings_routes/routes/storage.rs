use axum::response::Response;
use betterlite_config::sections::settings::JsonValue;
use betterlite_models::model_registration::JsonObject;

use super::super::port::ConfigOverlayPort;
use super::super::port::ConfigSnapshot;
use super::super::port::LitellmSettingUpdate;
use super::LITELLM_SETTINGS;
use super::NO_DATABASE;
use super::STORE_MODEL_IN_DB_REQUIRED;
use super::errors::configuration_failure;
use super::errors::save_failure;

// Some is the 500 to answer with, None means both guards allow the write.
pub(super) async fn require_writable(port: &dyn ConfigOverlayPort) -> Option<Response> {
    if !port.database_connected() {
        return Some(configuration_failure(NO_DATABASE));
    }
    if !port.store_model_in_db().await {
        return Some(configuration_failure(STORE_MODEL_IN_DB_REQUIRED));
    }
    None
}

// Some is the prefixed 500 to answer with, None means the section was saved and then published.
pub(super) async fn persist(
    port: &dyn ConfigOverlayPort,
    key: &'static str,
    values: JsonValue,
    prefix: &str,
) -> Option<Response> {
    let mut snapshot = match port.reload_config().await {
        Ok(snapshot) => snapshot,
        Err(error) => return Some(save_failure(prefix, &error.to_string())),
    };
    // an empty typed map becomes the wire document, since json!({}) names the banned Map type
    let absent = serde_json::json!(JsonObject::new());
    let section = snapshot
        .values
        .entry(LITELLM_SETTINGS.to_owned())
        .or_insert(absent);
    let JsonValue::Object(settings) = section else {
        return Some(save_failure(
            prefix,
            "litellm_settings is not a JSON object",
        ));
    };
    settings.insert(key.to_owned(), values.clone());
    if let Err(error) = port.save_config(&mut snapshot).await {
        return Some(save_failure(prefix, &error.to_string()));
    }
    port.publish_setting(LitellmSettingUpdate { key, value: values });
    None
}

pub(super) fn map_value(snapshot: &ConfigSnapshot, key: &str) -> JsonValue {
    let Some(JsonValue::Object(settings)) = snapshot.values.get(LITELLM_SETTINGS) else {
        return serde_json::json!(JsonObject::new());
    };
    settings
        .get(key)
        .map_or_else(|| serde_json::json!(JsonObject::new()), Clone::clone)
}
