use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse as _, Response};
use betterlite_models::decisions::Json as JsonValue;
use betterlite_server_base::json_body::json_error_position;
use serde::Serialize;
use serde::de::{DeserializeOwned, IgnoredAny};
use serde_json::{Deserializer, error::Category};
use serde_path_to_error::Segment;

use super::VantageExportError;

pub(super) fn decode<T>(bytes: &[u8]) -> Result<T, VantageExportError>
where
    T: DeserializeOwned,
{
    if bytes.is_empty() {
        return Err(VantageExportError::Missing);
    }
    // serde also accepts structs as sequences, but these two endpoints require an object.
    if !bytes.trim_ascii().starts_with(b"{") {
        serde_json::from_slice::<IgnoredAny>(bytes).map_err(|error| syntax(bytes, error))?;
        return Err(VantageExportError::Object);
    }
    let mut decoder = Deserializer::from_slice(bytes);
    let value = match serde_path_to_error::deserialize(&mut decoder) {
        Ok(value) => value,
        Err(source) => {
            if matches!(source.inner().classify(), Category::Syntax | Category::Eof) {
                return Err(syntax(bytes, source.into_inner()));
            }
            // FastAPI parses the whole document before pydantic validates any field.
            serde_json::from_slice::<JsonValue>(bytes).map_err(|error| syntax(bytes, error))?;
            return Err(VantageExportError::Invalid(Box::new(source)));
        }
    };
    decoder.end().map_err(|error| syntax(bytes, error))?;
    Ok(value)
}

fn syntax(bytes: &[u8], error: serde_json::Error) -> VantageExportError {
    VantageExportError::Syntax {
        position: json_error_position(bytes, &error),
        error,
    }
}

#[derive(Serialize)]
struct Validation<'field> {
    detail: [Issue<'field>; 1],
}
#[derive(Serialize)]
struct Issue<'field> {
    r#type: &'static str,
    loc: Vec<Loc<'field>>,
    msg: &'static str,
}
#[derive(Serialize)]
#[serde(untagged)]
enum Loc<'field> {
    Field(&'field str),
    Position(usize),
}

pub(super) fn validation(kind: &'static str, field: Option<&str>) -> Response {
    let mut loc = vec![Loc::Field("body")];
    loc.extend(field.map(Loc::Field));
    response(kind, loc)
}

pub(super) fn invalid_json(position: usize) -> Response {
    response(
        "json_invalid",
        vec![Loc::Field("body"), Loc::Position(position)],
    )
}

fn response(kind: &'static str, loc: Vec<Loc<'_>>) -> Response {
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
