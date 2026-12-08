use betterlite_db::budget_permission_rows::JsonData;

// _ERROR_DETAIL / _JSON_OBJECT: an HTTPException's detail, or any other exception's own text
pub enum Failure<'failure> {
    Http(&'failure JsonData),
    Other(&'failure str),
}

// _error_message: detail.error for a mapping detail, the mapping or string detail otherwise, str(exc) for the rest
#[must_use]
pub fn error_message(failure: &Failure<'_>) -> String {
    match *failure {
        Failure::Other(text) => text.to_owned(),
        Failure::Http(detail) => http_detail_message(detail),
    }
}

fn http_detail_message(detail: &JsonData) -> String {
    let JsonData::Object(fields) = detail else {
        return value_text(detail);
    };
    fields
        .get("error")
        .map_or_else(|| value_text(detail), |error| value_text(error))
}

// Python's str() on a non-string value is runtime text; betterlite renders the same value as standard JSON
fn value_text(value: &JsonData) -> String {
    match value {
        JsonData::String(text) => text.clone(),
        JsonData::Null
        | JsonData::Bool(_)
        | JsonData::Number(_)
        | JsonData::Array(_)
        | JsonData::Object(_) => serde_json::to_string(value).unwrap_or_default(),
    }
}
