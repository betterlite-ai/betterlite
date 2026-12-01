use betterlite_config::sections::settings::JsonValue;
use betterlite_openai::openai_base_config::Object as JsonMap;

use super::{
    FLOAT_MESSAGE, INTEGER_MESSAGE, Issue, MODEL_ATTRIBUTES_MESSAGE, STRING_MESSAGE, issue,
};

pub(super) fn optional_hyperparameters(
    fields: &JsonMap,
    issues: &mut Vec<Issue>,
) -> Option<JsonMap> {
    match fields.get("hyperparameters") {
        None | Some(JsonValue::Null) => None,
        Some(JsonValue::Object(entries)) => Some(validated_entries(entries, issues)),
        Some(
            JsonValue::Bool(_) | JsonValue::Number(_) | JsonValue::String(_) | JsonValue::Array(_),
        ) => {
            issues.push(issue(
                "model_attributes_type",
                &["body", "hyperparameters"],
                MODEL_ATTRIBUTES_MESSAGE,
            ));
            None
        }
    }
}

fn validated_entries(entries: &JsonMap, issues: &mut Vec<Issue>) -> JsonMap {
    let mut kept = JsonMap::new();
    for (name, value) in entries {
        if value.is_null() {
            continue;
        }
        if let Some(checked) = checked_hyperparameter(name, value, issues) {
            kept.insert(name.clone(), checked);
        }
    }
    kept
}

fn checked_hyperparameter(
    name: &str,
    value: &JsonValue,
    issues: &mut Vec<Issue>,
) -> Option<JsonValue> {
    match name {
        "batch_size" | "n_epochs" => count_value(name, value, issues),
        "learning_rate_multiplier" => rate_value(name, value, issues),
        _other => Some(value.clone()),
    }
}

fn count_value(name: &str, value: &JsonValue, issues: &mut Vec<Issue>) -> Option<JsonValue> {
    match value {
        JsonValue::String(_) => Some(value.clone()),
        JsonValue::Number(number) if number.as_i64().is_some() => Some(value.clone()),
        JsonValue::Null
        | JsonValue::Bool(_)
        | JsonValue::Number(_)
        | JsonValue::Array(_)
        | JsonValue::Object(_) => {
            issues.push(issue(
                "string_type",
                &["body", "hyperparameters", name, "str"],
                STRING_MESSAGE,
            ));
            issues.push(issue(
                "int_type",
                &["body", "hyperparameters", name, "int"],
                INTEGER_MESSAGE,
            ));
            None
        }
    }
}

fn rate_value(name: &str, value: &JsonValue, issues: &mut Vec<Issue>) -> Option<JsonValue> {
    match value {
        JsonValue::String(_) | JsonValue::Number(_) => Some(value.clone()),
        JsonValue::Null | JsonValue::Bool(_) | JsonValue::Array(_) | JsonValue::Object(_) => {
            issues.push(issue(
                "string_type",
                &["body", "hyperparameters", name, "str"],
                STRING_MESSAGE,
            ));
            issues.push(issue(
                "float_type",
                &["body", "hyperparameters", name, "float"],
                FLOAT_MESSAGE,
            ));
            None
        }
    }
}
