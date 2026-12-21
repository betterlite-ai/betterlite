use super::error::PatchError;
use crate::error_handlers::request::{LocationPart, ValidationIssue};
use betterlite_server_base::json_body::json_error_position;
use betterlite_server_management::scim_records::patch::Patch;
use serde_json::Deserializer;
use serde_path_to_error::Segment;

pub(super) fn decode(bytes: &[u8]) -> Result<Patch, PatchError> {
    let mut loc = vec![LocationPart::Field("body".to_owned())];
    let mut input = Deserializer::from_slice(bytes);
    let error = match serde_path_to_error::deserialize(&mut input) {
        Ok(request) => match input.end() {
            Ok(()) => return Ok(request),
            Err(trailing) => trailing,
        },
        Err(failure) => {
            loc.extend(failure.path().iter().filter_map(|segment| match segment {
                Segment::Map { key } => Some(LocationPart::Field(key.clone())),
                Segment::Seq { index } => Some(LocationPart::Index(*index)),
                Segment::Enum { .. } | Segment::Unknown => None,
            }));
            failure.into_inner()
        }
    };
    let (kind, message) = if bytes.is_empty() || bytes.trim_ascii() == b"null" {
        ("missing", "Field required")
    } else if error.is_data() {
        data_issue(&error.to_string(), &mut loc)
    } else {
        loc.truncate(1);
        loc.push(LocationPart::Index(json_error_position(bytes, &error)));
        ("json_invalid", "JSON decode error")
    };
    Err(PatchError::Validation(ValidationIssue {
        loc,
        error_type: kind.to_owned(),
        msg: message.to_owned(),
    }))
}

fn data_issue(text: &str, loc: &mut Vec<LocationPart>) -> (&'static str, &'static str) {
    if let Some((field, _)) = text
        .strip_prefix("missing field `")
        .and_then(|rest| rest.split_once('`'))
    {
        loc.push(LocationPart::Field(field.to_owned()));
        ("missing", "Field required")
    } else if text.starts_with("op must be") {
        (
            "value_error",
            "Value error, op must be add, remove, or replace",
        )
    } else if text.contains("expected a string") {
        ("string_type", "Input should be a valid string")
    } else if text.contains("expected a sequence") {
        ("list_type", "Input should be a valid list")
    } else {
        (
            "model_attributes_type",
            "Input should be a valid dictionary or object to extract fields from",
        )
    }
}
