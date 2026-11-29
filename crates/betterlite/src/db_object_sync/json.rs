use betterlite_config::sections::settings::JsonValue;
use betterlite_models::decisions::Json;

// A router entry carries search_tool_info and extra params as the decision JSON enum, while config values arrive as serde_json's
pub(super) fn decision_json(value: &JsonValue) -> Json {
    match value {
        JsonValue::Null => Json::Null,
        JsonValue::Bool(flag) => Json::Bool(*flag),
        JsonValue::Number(number) => Json::Number(number.clone()),
        JsonValue::String(text) => Json::Text(text.clone()),
        JsonValue::Array(entries) => Json::List(entries.iter().map(decision_json).collect()),
        JsonValue::Object(fields) => Json::Object(
            fields
                .iter()
                .map(|(key, entry)| (key.clone(), decision_json(entry)))
                .collect(),
        ),
    }
}

mod tests;
