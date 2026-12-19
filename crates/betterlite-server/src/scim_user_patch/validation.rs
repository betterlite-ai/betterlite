use crate::error_handlers::request::{LocationPart, ValidationIssue};
use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse as _, Response};
use betterlite_server_management::scim_records::patch::Patch;
use serde::Serialize;
use serde_json::Deserializer;
use serde_path_to_error::Segment;

#[derive(Serialize)]
struct ValidationBody {
    detail: [ValidationIssue; 1],
}

pub(super) fn decode(body: &[u8]) -> Result<Patch, Box<Response>> {
    let mut decoder = Deserializer::from_slice(body);
    let mut loc = vec![LocationPart::Field("body".to_owned())];
    let (kind, msg) = match serde_path_to_error::deserialize(&mut decoder) {
        Ok(patch) => match decoder.end() {
            Ok(()) => return Ok(patch),
            Err(error) => issue(&error, &mut loc),
        },
        Err(error) => {
            for part in error.path() {
                match part {
                    Segment::Seq { index } => loc.push(LocationPart::Index(*index)),
                    Segment::Map { key } => loc.push(LocationPart::Field(key.clone())),
                    Segment::Unknown | Segment::Enum { .. } => {}
                }
            }
            issue(error.inner(), &mut loc)
        }
    };
    let detail = [ValidationIssue {
        error_type: kind.to_owned(),
        loc,
        msg: msg.to_owned(),
    }];
    Err(Box::new(
        (
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(ValidationBody { detail }),
        )
            .into_response(),
    ))
}

fn issue(error: &serde_json::Error, loc: &mut Vec<LocationPart>) -> (&'static str, &'static str) {
    if !error.is_data() {
        loc.truncate(1);
        loc.push(LocationPart::Index(error.column().saturating_sub(1)));
        return ("json_invalid", "JSON decode error");
    }
    let text = error.to_string();
    if let Some(name) = text
        .strip_prefix("missing field `")
        .and_then(|rest| rest.split_once('`'))
    {
        loc.push(LocationPart::Field(name.0.to_owned()));
        return ("missing", "Field required");
    }
    if text.starts_with("op must be") {
        return (
            "value_error",
            "Value error, op must be add, remove, or replace",
        );
    }
    if text.contains("expected a sequence") {
        return ("list_type", "Input should be a valid list");
    }
    if text.contains("expected a string") {
        return ("string_type", "Input should be a valid string");
    }
    (
        "model_attributes_type",
        "Input should be a valid dictionary or object to extract fields from",
    )
}
