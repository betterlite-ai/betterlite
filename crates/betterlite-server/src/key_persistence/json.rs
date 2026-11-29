use std::collections::BTreeMap;

use betterlite_db::budget_permission_rows::JsonData;
use betterlite_models::decisions::Json;

// the model crate's decision JSON and the database row JSON hold the same values
pub fn decision_from(value: &JsonData) -> Json {
    match value {
        JsonData::Null => Json::Null,
        JsonData::Bool(flag) => Json::Bool(*flag),
        JsonData::Number(number) => Json::Number(number.clone()),
        JsonData::String(text) => Json::Text(text.clone()),
        JsonData::Array(items) => Json::List(items.iter().map(decision_from).collect()),
        JsonData::Object(fields) => Json::Object(
            fields
                .iter()
                .map(|(name, item)| (name.clone(), decision_from(item)))
                .collect(),
        ),
    }
}

pub fn text_list(values: &[String]) -> JsonData {
    JsonData::Array(values.iter().cloned().map(JsonData::String).collect())
}

// LiteLLM reads the stored string back with yaml.safe_load and keeps {} when the text is not YAML
pub fn router_settings(value: &JsonData) -> JsonData {
    let JsonData::String(text) = value else {
        return value.clone();
    };
    serde_saphyr::from_str::<JsonData>(text).unwrap_or(JsonData::Object(BTreeMap::new()))
}
