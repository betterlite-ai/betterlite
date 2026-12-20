use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde::Serialize;
use serde::de::{DeserializeOwned, IgnoredAny};
use serde_json::{Deserializer, error::Category};
use serde_path_to_error::Segment;

use super::VantageExportError;

pub(super) fn decode<T: DeserializeOwned>(bytes: &[u8]) -> Result<T, VantageExportError> {
    let input = bytes.trim_ascii();
    if input.is_empty() || input == b"null" {
        return Err(VantageExportError::Missing);
    }
    // serde also accepts structs as sequences, but these two endpoints require an object.
    if !input.starts_with(b"{") {
        serde_json::from_slice::<IgnoredAny>(input).map_err(VantageExportError::Syntax)?;
        return Err(VantageExportError::Object);
    }
    let mut decoder = Deserializer::from_slice(input);
    let value = serde_path_to_error::deserialize(&mut decoder)
        .map_err(|source| VantageExportError::Invalid(Box::new(source)))?;
    decoder.end().map_err(VantageExportError::Syntax)?;
    Ok(value)
}

#[derive(Serialize)]
struct Validation<'field> {
    detail: [Issue<'field>; 1],
}
#[derive(Serialize)]
struct Issue<'field> {
    r#type: &'static str,
    loc: Vec<&'field str>,
    msg: &'static str,
}

pub(super) fn validation(kind: &'static str, field: Option<&str>) -> Response {
    let mut loc = vec!["body"];
    loc.extend(field);
    let issue = Issue {
        r#type: kind,
        loc,
        msg: "The request body does not match the export operation",
    };
    (
        StatusCode::UNPROCESSABLE_ENTITY,
        Json(Validation { detail: [issue] }),
    )
        .into_response()
}

pub(super) fn invalid(source: &serde_path_to_error::Error<serde_json::Error>) -> Response {
    if matches!(source.inner().classify(), Category::Syntax | Category::Eof) {
        return validation("json_invalid", None);
    }
    let message = source.inner().to_string();
    if let Some((field, _)) = message
        .strip_prefix("unknown field `")
        .and_then(|rest| rest.split_once('`'))
    {
        return validation("extra_forbidden", Some(field));
    }
    let field = source.path().iter().find_map(|part| {
        if let Segment::Map { key } = part {
            Some(key.as_str())
        } else {
            None
        }
    });
    let kind = match field {
        Some("limit") if message.starts_with("invalid type: string") => "int_parsing",
        Some("limit") if message.starts_with("invalid type: floating point") => "int_from_float",
        Some("limit") => "int_type",
        Some("start_time_utc" | "end_time_utc") if message.contains("untagged enum") => {
            "datetime_type"
        }
        Some("start_time_utc" | "end_time_utc") => "datetime_from_date_parsing",
        Some(_) | None => "value_error",
    };
    validation(kind, field)
}
