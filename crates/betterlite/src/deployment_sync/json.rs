use betterlite_config::sections::settings::JsonValue;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;

// get_config hands the merged file and database config back as the decision JSON enum.
pub(super) fn config_json(value: &JsonValue) -> Json {
    match value {
        JsonValue::Null => Json::Null,
        JsonValue::Bool(flag) => Json::Bool(*flag),
        JsonValue::Number(number) => Json::Number(number.clone()),
        JsonValue::String(text) => Json::Text(text.clone()),
        JsonValue::Array(items) => Json::List(items.iter().map(config_json).collect()),
        JsonValue::Object(fields) => Json::Object(
            fields
                .iter()
                .map(|(name, item)| (name.clone(), config_json(item)))
                .collect(),
        ),
    }
}

// model_list entries are mappings; a value of another shape is the wrong type, which the caller names.
pub(super) fn config_object(value: &JsonValue) -> Option<JsonObject> {
    let Json::Object(fields) = config_json(value) else {
        return None;
    };
    Some(fields)
}
