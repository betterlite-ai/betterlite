mod deployment;
mod routing;

pub(super) use routing::route_model;

use betterlite_config::sections::settings::JsonValue;
use betterlite_openai::openai_base_config::Object;

type FieldValidator = (&'static str, fn(&JsonValue) -> bool);

pub(super) fn validate_argument_fields(data: &Object) -> Option<&'static str> {
    let fields: [FieldValidator; 5] = [
        ("query", |value| value.is_string() || value.is_array()),
        ("vector_store_id", JsonValue::is_string),
        ("custom_llm_provider", JsonValue::is_string),
        ("timeout", |value| value.as_f64().is_some()),
        ("request_timeout", |value| value.as_f64().is_some()),
    ];
    for (field, valid) in fields {
        if data
            .get(field)
            .is_some_and(|value| !value.is_null() && !valid(value))
        {
            return Some(field);
        }
    }
    match data.get("extra_headers") {
        None | Some(JsonValue::Null) => None,
        Some(JsonValue::Object(headers)) if headers.values().all(JsonValue::is_string) => None,
        Some(_) => Some("extra_headers"),
    }
}
