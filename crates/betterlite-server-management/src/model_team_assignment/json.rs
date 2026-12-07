use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use rust_decimal::Decimal;
use serde_json::Number;

// exclude_none over a pydantic model: a null reads as absent and every other value is kept.
#[must_use]
pub fn without_nulls(object: &JsonObject) -> JsonObject {
    object
        .iter()
        .filter(|(_key, value)| !matches!(value, Json::Null))
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect()
}

#[must_use]
pub fn text_field<'json>(object: &'json JsonObject, field: &str) -> Option<&'json str> {
    match object.get(field) {
        Some(Json::Text(text)) => Some(text),
        Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_))
        | None => None,
    }
}

#[must_use]
pub fn object_field<'json>(object: &'json JsonObject, field: &str) -> Option<&'json JsonObject> {
    match object.get(field) {
        Some(Json::Object(inner)) => Some(inner),
        Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_))
        | None => None,
    }
}

// Python's == over JSON values: numbers compare by value, so 1 and 1.0 are equal.
#[must_use]
pub fn json_equal(left: &Json, right: &Json) -> bool {
    match (left, right) {
        (Json::Number(left_number), Json::Number(right_number)) => {
            same_number(left_number, right_number)
        }
        (Json::List(left_items), Json::List(right_items)) => {
            left_items.len() == right_items.len()
                && left_items
                    .iter()
                    .zip(right_items)
                    .all(|(left_item, right_item)| json_equal(left_item, right_item))
        }
        (Json::Object(left_fields), Json::Object(right_fields)) => {
            left_fields.len() == right_fields.len()
                && left_fields.iter().all(|(key, left_field)| {
                    right_fields
                        .get(key)
                        .is_some_and(|right_field| json_equal(left_field, right_field))
                })
        }
        _ => left == right,
    }
}

fn same_number(left: &Number, right: &Number) -> bool {
    match (decimal_of(left), decimal_of(right)) {
        (Some(left_value), Some(right_value)) => left_value == right_value,
        _ => left == right,
    }
}

fn decimal_of(number: &Number) -> Option<Decimal> {
    let text = number.to_string();
    text.parse::<Decimal>()
        .or_else(|_error| Decimal::from_scientific(&text))
        .ok()
}
