use std::cmp::Ordering;

use betterlite_config::sections::settings::JsonValue as ConfigJson;
use betterlite_db::mcp_stored_contracts::JsonValue as StoredJson;

// LiteLLM tests data.get("redirect_uris") for truthiness, so any non-empty value takes the DCR branch
pub(super) fn redirect_uris_supplied(value: Option<&ConfigJson>) -> bool {
    let Some(present) = value else {
        return false;
    };
    if present.is_null() {
        return false;
    }
    if let Some(flag) = present.as_bool() {
        return flag;
    }
    if let Some(number) = present.as_f64() {
        return number.partial_cmp(&0.0_f64) != Some(Ordering::Equal);
    }
    if let Some(text) = present.as_str() {
        return !text.is_empty();
    }
    if let Some(items) = present.as_array() {
        return !items.is_empty();
    }
    present
        .as_object()
        .is_some_and(|entries| !entries.is_empty())
}

pub(super) fn stored_value(value: &ConfigJson) -> StoredJson {
    match value {
        ConfigJson::Null => StoredJson::Null,
        ConfigJson::Bool(flag) => StoredJson::Bool(*flag),
        ConfigJson::Number(number) => StoredJson::Number(number.clone()),
        ConfigJson::String(text) => StoredJson::String(text.clone()),
        ConfigJson::Array(items) => StoredJson::Array(items.iter().map(stored_value).collect()),
        ConfigJson::Object(entries) => StoredJson::Object(
            entries
                .iter()
                .map(|(field, item)| (field.clone(), stored_value(item)))
                .collect(),
        ),
    }
}
