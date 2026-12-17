use betterlite_auth::auth_model_lists::credential::CredentialEntry;
use betterlite_config::credentials::CredentialItem;
use betterlite_config::sections::includes::ConfigMap;
use betterlite_config::sections::settings::JsonValue;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_models::decisions::Json;
use betterlite_reporting::safe_proxy_config::{ConfigObject, ConfigValue};
use serde_json::Number;

pub(super) fn json_object(fields: &ConfigObject) -> ConfigMap {
    fields
        .iter()
        .map(|(key, value)| {
            (
                key.clone(),
                convert_node::<JsonValue>(value, &JsonValue::Null),
            )
        })
        .collect()
}

pub(super) trait ConfigNode: Sized {
    fn from_flag(value: bool) -> Self;
    fn from_number(value: Number) -> Self;
    fn from_text(value: String) -> Self;
    fn from_list(items: Vec<Self>) -> Self;
    fn from_object(fields: Vec<(String, Self)>) -> Self;
}

pub(super) fn convert_node<T: ConfigNode + Clone>(value: &ConfigValue, null: &T) -> T {
    match value {
        ConfigValue::Null => null.clone(),
        ConfigValue::Bool(flag) => T::from_flag(*flag),
        ConfigValue::Number(number) => T::from_number(number.clone()),
        ConfigValue::Text(text) => T::from_text(text.clone()),
        ConfigValue::List(items) => {
            T::from_list(items.iter().map(|item| convert_node(item, null)).collect())
        }
        ConfigValue::Object(fields) => T::from_object(
            fields
                .iter()
                .map(|(key, field)| (key.clone(), convert_node(field, null)))
                .collect(),
        ),
    }
}

impl ConfigNode for JsonValue {
    fn from_flag(value: bool) -> Self {
        JsonValue::Bool(value)
    }

    fn from_number(value: Number) -> Self {
        JsonValue::Number(value)
    }

    fn from_text(value: String) -> Self {
        JsonValue::String(value)
    }

    fn from_list(items: Vec<Self>) -> Self {
        JsonValue::Array(items)
    }

    fn from_object(fields: Vec<(String, Self)>) -> Self {
        JsonValue::Object(fields.into_iter().collect())
    }
}

impl ConfigNode for Json {
    fn from_flag(value: bool) -> Self {
        Json::Bool(value)
    }

    fn from_number(value: Number) -> Self {
        Json::Number(value)
    }

    fn from_text(value: String) -> Self {
        Json::Text(value)
    }

    fn from_list(items: Vec<Self>) -> Self {
        Json::List(items)
    }

    fn from_object(fields: Vec<(String, Self)>) -> Self {
        Json::Object(fields.into_iter().collect())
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
