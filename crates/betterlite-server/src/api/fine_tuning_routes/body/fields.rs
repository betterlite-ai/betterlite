use betterlite_config::sections::settings::JsonValue;
use betterlite_openai::openai_base_config::Object as JsonMap;

use super::job::CreateProvider;
use super::{
    CREATE_LITERAL_MESSAGE, FIELD_REQUIRED, INTEGER_MESSAGE, Issue, LIST_MESSAGE, STRING_MESSAGE,
    indexed_issue, issue,
};

pub(super) fn required_text(
    fields: &JsonMap,
    name: &'static str,
    issues: &mut Vec<Issue>,
) -> Option<String> {
    match fields.get(name) {
        None => {
            issues.push(issue("missing", &["body", name], FIELD_REQUIRED));
            None
        }
        Some(JsonValue::String(text)) => Some(text.clone()),
        Some(
            JsonValue::Null
            | JsonValue::Bool(_)
            | JsonValue::Number(_)
            | JsonValue::Array(_)
            | JsonValue::Object(_),
        ) => {
            issues.push(issue("string_type", &["body", name], STRING_MESSAGE));
            None
        }
    }
}

pub(super) fn optional_text(
    fields: &JsonMap,
    name: &'static str,
    issues: &mut Vec<Issue>,
) -> Option<String> {
    match fields.get(name) {
        None | Some(JsonValue::Null) => None,
        Some(JsonValue::String(text)) => Some(text.clone()),
        Some(
            JsonValue::Bool(_) | JsonValue::Number(_) | JsonValue::Array(_) | JsonValue::Object(_),
        ) => {
            issues.push(issue("string_type", &["body", name], STRING_MESSAGE));
            None
        }
    }
}

pub(super) fn optional_integer(
    fields: &JsonMap,
    name: &'static str,
    issues: &mut Vec<Issue>,
) -> Option<i64> {
    match fields.get(name) {
        None | Some(JsonValue::Null) => None,
        Some(JsonValue::Number(number)) => match number.as_i64() {
            Some(value) => Some(value),
            None => {
                issues.push(issue("int_type", &["body", name], INTEGER_MESSAGE));
                None
            }
        },
        Some(
            JsonValue::Bool(_) | JsonValue::String(_) | JsonValue::Array(_) | JsonValue::Object(_),
        ) => {
            issues.push(issue("int_type", &["body", name], INTEGER_MESSAGE));
            None
        }
    }
}

pub(super) fn optional_provider(
    fields: &JsonMap,
    issues: &mut Vec<Issue>,
) -> Option<CreateProvider> {
    match fields.get("custom_llm_provider") {
        None | Some(JsonValue::Null) => None,
        Some(JsonValue::String(text)) => match CreateProvider::parse(text) {
            Some(provider) => Some(provider),
            None => {
                issues.push(issue(
                    "literal_error",
                    &["body", "custom_llm_provider"],
                    CREATE_LITERAL_MESSAGE,
                ));
                None
            }
        },
        Some(
            JsonValue::Bool(_) | JsonValue::Number(_) | JsonValue::Array(_) | JsonValue::Object(_),
        ) => {
            issues.push(issue(
                "literal_error",
                &["body", "custom_llm_provider"],
                CREATE_LITERAL_MESSAGE,
            ));
            None
        }
    }
}

pub(super) fn optional_integrations(
    fields: &JsonMap,
    issues: &mut Vec<Issue>,
) -> Option<Vec<String>> {
    match fields.get("integrations") {
        None | Some(JsonValue::Null) => None,
        Some(JsonValue::Array(items)) => {
            let mut names = Vec::with_capacity(items.len());
            for (index, item) in items.iter().enumerate() {
                match item {
                    JsonValue::String(text) => names.push(text.clone()),
                    JsonValue::Null
                    | JsonValue::Bool(_)
                    | JsonValue::Number(_)
                    | JsonValue::Array(_)
                    | JsonValue::Object(_) => issues.push(indexed_issue(
                        "string_type",
                        "integrations",
                        index,
                        STRING_MESSAGE,
                    )),
                }
            }
            Some(names)
        }
        Some(
            JsonValue::Bool(_) | JsonValue::Number(_) | JsonValue::String(_) | JsonValue::Object(_),
        ) => {
            issues.push(issue("list_type", &["body", "integrations"], LIST_MESSAGE));
            None
        }
    }
}
