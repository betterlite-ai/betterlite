use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::identity_rows::Payload;

pub const SCIM_ACTIVE_METADATA_KEY: &str = "scim_active";

mod tests;

// _scim_active_value: absent, null and empty metadata have no active value, and any other value is read with Python's truthiness.
#[must_use]
pub fn scim_active_value(metadata: Option<&Payload>) -> Option<bool> {
    let payload = metadata?;
    if payload.0.is_empty() {
        return None;
    }
    let field = payload.0.get(SCIM_ACTIVE_METADATA_KEY)?;
    if field == &JsonData::Null {
        return None;
    }
    Some(truthy(field))
}

fn truthy(field: &JsonData) -> bool {
    match field {
        JsonData::Null => false,
        JsonData::Bool(flag) => *flag,
        JsonData::Number(number) => number
            .as_f64()
            .is_some_and(|magnitude| magnitude.abs() > 0.0),
        JsonData::String(text) => !text.is_empty(),
        JsonData::Array(items) => !items.is_empty(),
        JsonData::Object(entries) => !entries.is_empty(),
    }
}
