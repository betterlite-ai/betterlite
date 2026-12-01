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
        Some(JsonValue::Object(entries)) => Some(validated_entries(entries, issues)),
        Some(JsonValue::Null) | None => None,
        Some(_other) => {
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
        "batch_size" | "n_epochs" => number_value(name, value, NumberKind::Count, issues),
        "learning_rate_multiplier" => number_value(name, value, NumberKind::Rate, issues),
        _other => Some(value.clone()),
    }
}

#[derive(Clone, Copy)]
enum NumberKind {
    Count,
    Rate,
}

// both counts and rates accept their text form, and a count must be a whole number
fn number_value(
    name: &str,
    value: &JsonValue,
    kind: NumberKind,
    issues: &mut Vec<Issue>,
) -> Option<JsonValue> {
    let accepted = match value {
        JsonValue::String(_) => true,
        JsonValue::Number(number) => match kind {
            NumberKind::Count => number.as_i64().is_some(),
            NumberKind::Rate => true,
        },
        JsonValue::Null | JsonValue::Bool(_) | JsonValue::Array(_) | JsonValue::Object(_) => false,
    };
    if accepted {
        return Some(value.clone());
    }
    issues.push(issue(
        "string_type",
        &["body", "hyperparameters", name, "str"],
        STRING_MESSAGE,
    ));
    match kind {
        NumberKind::Count => issues.push(issue(
            "int_type",
            &["body", "hyperparameters", name, "int"],
            INTEGER_MESSAGE,
        )),
        NumberKind::Rate => issues.push(issue(
            "float_type",
            &["body", "hyperparameters", name, "float"],
            FLOAT_MESSAGE,
        )),
    }
    None
}
