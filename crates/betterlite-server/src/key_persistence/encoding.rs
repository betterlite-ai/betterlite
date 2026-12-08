use std::collections::BTreeMap;
use std::str::FromStr as _;

use betterlite_db::budget_permission_rows::JsonData;
use rust_decimal::Decimal;
use serde_json::Number;

use super::Row;

// LiteLLM hands prisma the json.dumps text, and prisma sends a Json field as that raw JSON text, so the column holds what the text encodes.
pub(super) fn encoded(
    value: Option<&BTreeMap<String, JsonData>>,
    absent: &str,
) -> Result<JsonData, serde_json::Error> {
    match value {
        Some(present) => Ok(JsonData::Object(present.clone())),
        None => serde_json::from_str(absent),
    }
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
    data.insert(
        name.to_owned(),
        value.map_or(JsonData::Null, |text| JsonData::String(text.to_owned())),
    );
}

pub(super) fn put_integer(data: &mut Row, name: &str, value: Option<i64>) {
    data.insert(
        name.to_owned(),
        value.map_or(JsonData::Null, |number| {
            JsonData::Number(Number::from(number))
        }),
    );
}
