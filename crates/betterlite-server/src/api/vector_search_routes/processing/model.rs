mod deployment;
mod routing;

pub(super) use routing::route_model;

use betterlite_config::sections::settings::JsonValue;
use betterlite_openai::openai_base_config::Object;

type FieldValidator = (&'static str, fn(&JsonValue) -> bool);
type InvalidArgumentField<'data> = (&'static str, &'data JsonValue);

pub(super) fn validate_argument_fields(data: &Object) -> Option<InvalidArgumentField<'_>> {
    let fields: [FieldValidator; 5] = [
        ("query", |value: &JsonValue| {
            matches!(
                value,
                JsonValue::String(_) | JsonValue::Array(_) | JsonValue::Null
            )
        }),
        ("vector_store_id", |value: &JsonValue| {
            matches!(value, JsonValue::String(_) | JsonValue::Null)
        }),
        ("custom_llm_provider", |value: &JsonValue| {
            matches!(value, JsonValue::String(_) | JsonValue::Null)
        }),
        ("timeout", |value: &JsonValue| {
            value.as_f64().is_some() || value.is_null()
        }),
        ("request_timeout", |value: &JsonValue| {
            value.as_f64().is_some() || value.is_null()
        }),
    ];
    for (field, valid) in fields {
        if let Some(value) = data.get(field).filter(|value| !valid(value)) {
            return Some((field, value));
        }
    }
    match data.get("extra_headers") {
        None | Some(JsonValue::Null) => {}
        Some(JsonValue::Object(headers)) if headers.values().all(JsonValue::is_string) => {}
        Some(value) => return Some(("extra_headers", value)),
    }
    None
}
