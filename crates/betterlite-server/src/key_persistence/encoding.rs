use std::collections::BTreeMap;
use std::str::FromStr as _;

use betterlite_db::budget_permission_rows::JsonData;
use rust_decimal::Decimal;
use serde_json::Number;

use super::Row;
use super::json::text_list;

// LiteLLM stores these blobs as json.dumps text in a JSON column; None is the text "null".
pub(super) fn encoded(
    value: Option<&BTreeMap<String, JsonData>>,
) -> Result<JsonData, serde_json::Error> {
    let Some(value) = value else {
        return Ok(JsonData::String(String::from("null")));
    };
    let object = JsonData::Object(value.clone());
    Ok(JsonData::String(serde_json::to_string(&object)?))
}

pub(super) fn encoded_or_empty(
    value: Option<&BTreeMap<String, JsonData>>,
) -> Result<JsonData, serde_json::Error> {
    let Some(value) = value else {
        return Ok(JsonData::String(String::from("{}")));
    };
    let object = JsonData::Object(value.clone());
    Ok(JsonData::String(serde_json::to_string(&object)?))
}

pub(super) fn encoded_fallbacks(
    value: Option<&BTreeMap<String, Vec<String>>>,
) -> Result<JsonData, serde_json::Error> {
    let Some(value) = value else {
        return Ok(JsonData::String(String::from("{}")));
    };
    let object = JsonData::Object(
        value
            .iter()
            .map(|(name, models)| (name.clone(), text_list(models)))
            .collect(),
    );
    Ok(JsonData::String(serde_json::to_string(&object)?))
}

pub(super) fn optional_text(value: Option<&str>) -> JsonData {
    value.map_or(JsonData::Null, |text| JsonData::String(text.to_owned()))
}

pub(super) fn optional_integer(value: Option<i64>) -> JsonData {
    value.map_or(JsonData::Null, |number| {
        JsonData::Number(Number::from(number))
    })
}

// a float column keeps Python's number, so the stored decimal is written without trailing zeros
pub(super) fn money(value: Option<Decimal>) -> Result<JsonData, serde_json::Error> {
    let Some(amount) = value else {
        return Ok(JsonData::Null);
    };
    let text = amount.normalize().to_string();
    let number = Number::from_str(&text)?;
    Ok(JsonData::Number(number))
}

pub(super) fn put_text(data: &mut Row, name: &str, value: Option<&str>) {
    let encoded = optional_text(value);
    data.insert(name.to_owned(), encoded);
}

pub(super) fn put_integer(data: &mut Row, name: &str, value: Option<i64>) {
    let encoded = optional_integer(value);
    data.insert(name.to_owned(), encoded);
}
