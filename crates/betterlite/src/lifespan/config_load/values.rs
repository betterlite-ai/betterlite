use betterlite_auth::auth_model_lists::credential::CredentialEntry;
use betterlite_config::credentials::CredentialItem;
use betterlite_config::sections::includes::ConfigMap;
use betterlite_config::sections::settings::JsonValue;
use betterlite_config::types::Config;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_models::decisions::Json;
use betterlite_reporting::safe_proxy_config::{ConfigObject, ConfigValue};

pub(super) fn config_map(config: &Config) -> ConfigMap {
    let fields = &config.document.values;
    json_object(fields)
}

fn json_object(fields: &ConfigObject) -> ConfigMap {
    fields
        .iter()
        .map(|(key, value)| (key.clone(), json_value(value)))
        .collect()
}

pub(super) fn json_value(value: &ConfigValue) -> JsonValue {
    match value {
        ConfigValue::Null => JsonValue::Null,
        ConfigValue::Bool(flag) => JsonValue::Bool(*flag),
        ConfigValue::Number(number) => JsonValue::Number(number.clone()),
        ConfigValue::Text(text) => JsonValue::String(text.clone()),
        ConfigValue::List(items) => JsonValue::Array(items.iter().map(json_value).collect()),
        ConfigValue::Object(fields) => JsonValue::Object(json_object(fields).into_iter().collect()),
    }
}

pub(super) fn model_json(value: &ConfigValue) -> Json {
    match value {
        ConfigValue::Null => Json::Null,
        ConfigValue::Bool(flag) => Json::Bool(*flag),
        ConfigValue::Number(number) => Json::Number(number.clone()),
        ConfigValue::Text(text) => Json::Text(text.clone()),
        ConfigValue::List(items) => Json::List(items.iter().map(model_json).collect()),
        ConfigValue::Object(fields) => Json::Object(
            fields
                .iter()
                .map(|(key, field)| (key.clone(), model_json(field)))
                .collect(),
        ),
    }
}

fn credential_json(data: JsonData) -> Json {
    match data {
        JsonData::Null => Json::Null,
        JsonData::Bool(flag) => Json::Bool(flag),
        JsonData::Number(number) => Json::Number(number),
        JsonData::String(text) => Json::Text(text),
        JsonData::Array(items) => Json::List(items.into_iter().map(credential_json).collect()),
        JsonData::Object(fields) => Json::Object(
            fields
                .into_iter()
                .map(|(key, value)| (key, credential_json(value)))
                .collect(),
        ),
    }
}

pub(super) fn credential_entries(items: Vec<CredentialItem>) -> Vec<CredentialEntry> {
    items
        .into_iter()
        .map(|item| CredentialEntry {
            credential_name: item.credential_name,
            credential_values: item
                .credential_values
                .0
                .into_iter()
                .map(|(key, value)| (key, credential_json(value.expose_json())))
                .collect(),
        })
        .collect()
}
