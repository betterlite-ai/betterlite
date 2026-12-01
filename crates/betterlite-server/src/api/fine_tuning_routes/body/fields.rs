use betterlite_config::sections::settings::JsonValue;
use betterlite_openai::openai_base_config::Object as JsonMap;

use super::job::CreateProvider;
use super::{
    CREATE_LITERAL_MESSAGE, FIELD_REQUIRED, INTEGER_MESSAGE, Issue, LIST_MESSAGE, STRING_MESSAGE,
    indexed_issue, issue,
};

#[derive(Clone, Copy)]
pub(super) enum Presence {
    Required,
    Optional,
}

// the type each declared field narrows to, with the pydantic issue a value that doesn't fit reports
pub(super) trait FieldValue: Sized {
    const KIND: &'static str;
    const MESSAGE: &'static str;

    fn from_json(value: &JsonValue, name: &'static str, issues: &mut Vec<Issue>) -> Option<Self>;
}

impl FieldValue for String {
    const KIND: &'static str = "string_type";
    const MESSAGE: &'static str = STRING_MESSAGE;

    fn from_json(value: &JsonValue, _name: &'static str, _issues: &mut Vec<Issue>) -> Option<Self> {
        value.as_str().map(str::to_owned)
    }
}

impl FieldValue for i64 {
    const KIND: &'static str = "int_type";
    const MESSAGE: &'static str = INTEGER_MESSAGE;

    fn from_json(value: &JsonValue, _name: &'static str, _issues: &mut Vec<Issue>) -> Option<Self> {
        value.as_i64()
    }
}

impl FieldValue for CreateProvider {
    const KIND: &'static str = "literal_error";
    const MESSAGE: &'static str = CREATE_LITERAL_MESSAGE;

    fn from_json(value: &JsonValue, _name: &'static str, _issues: &mut Vec<Issue>) -> Option<Self> {
        value.as_str().and_then(Self::parse)
    }
}

impl FieldValue for Vec<String> {
    const KIND: &'static str = "list_type";
    const MESSAGE: &'static str = LIST_MESSAGE;

    fn from_json(value: &JsonValue, name: &'static str, issues: &mut Vec<Issue>) -> Option<Self> {
        let items = value.as_array()?;
        let mut names = Self::with_capacity(items.len());
        for (index, item) in items.iter().enumerate() {
            match item.as_str() {
                Some(text) => names.push(text.to_owned()),
                None => issues.push(indexed_issue("string_type", name, index, STRING_MESSAGE)),
            }
        }
        Some(names)
    }
}

pub(super) fn narrow<T>(
    fields: &JsonMap,
    name: &'static str,
    presence: Presence,
    issues: &mut Vec<Issue>,
) -> Option<T>
where
    T: FieldValue,
{
    match (fields.get(name), presence) {
        (None | Some(JsonValue::Null), Presence::Optional) => None,
        (None, Presence::Required) => {
            issues.push(issue("missing", &["body", name], FIELD_REQUIRED));
            None
        }
        (Some(value), _presence) => match T::from_json(value, name, issues) {
            Some(narrowed) => Some(narrowed),
            None => {
                issues.push(issue(T::KIND, &["body", name], T::MESSAGE));
                None
            }
        },
    }
}
