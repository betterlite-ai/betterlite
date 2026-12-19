use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse as _, Response};
use betterlite_server_management::scim_records::user::User;
use betterlite_server_management::scim_records::{
    ResourceKind, ScimRecordError, ScimResource, decode_scim_resource,
};
use serde::Serialize;
use serde_json::Deserializer;
use serde_path_to_error::Segment;

#[derive(Serialize)]
#[serde(untagged)]
enum Part {
    Name(String),
    Index(usize),
}

#[derive(Serialize)]
struct Issue {
    #[serde(rename = "type")]
    kind: &'static str,
    loc: Vec<Part>,
    msg: &'static str,
}

#[derive(Serialize)]
struct Invalid {
    detail: [Issue; 1],
}

pub(super) fn decode(body: &[u8]) -> Result<Box<User>, Box<Response>> {
    let issue = match decode_scim_resource(body, ResourceKind::User) {
        Ok(ScimResource::User(user)) => return Ok(user),
        Ok(ScimResource::Patch(_) | ScimResource::Group(_)) => {
            return Err(Box::new(StatusCode::INTERNAL_SERVER_ERROR.into_response()));
        }
        Err(ScimRecordError::Decode(error)) => describe(body, &error),
    };
    let invalid = Invalid { detail: [issue] };
    Err(Box::new(
        (StatusCode::UNPROCESSABLE_ENTITY, Json(invalid)).into_response(),
    ))
}

fn describe(body: &[u8], error: &serde_json::Error) -> Issue {
    let mut loc = vec![Part::Name("body".to_owned())];
    if body.is_empty() || body == b"null" {
        return Issue {
            kind: "missing",
            loc,
            msg: "Field required",
        };
    }
    if error.is_syntax() || error.is_eof() {
        let offset = if error.is_eof() {
            body.len()
        } else {
            error.column().saturating_sub(1)
        };
        loc.push(Part::Index(offset));
        return Issue {
            kind: "json_invalid",
            loc,
            msg: "JSON decode error",
        };
    }
    field_issue(body, error, loc)
}

fn field_issue(body: &[u8], error: &serde_json::Error, mut loc: Vec<Part>) -> Issue {
    // Only failed requests need the path through nested SCIM groups and addresses.
    let mut decoder = Deserializer::from_slice(body);
    if let Err(failure) = serde_path_to_error::deserialize::<_, User>(&mut decoder) {
        for segment in failure.path() {
            match segment {
                Segment::Map { key } => loc.push(Part::Name(key.clone())),
                Segment::Seq { index } => loc.push(Part::Index(*index)),
                Segment::Enum { .. } | Segment::Unknown => {}
            }
        }
    }
    let description = error.to_string();
    if let Some(field) = description
        .strip_prefix("missing field `")
        .and_then(|tail| tail.split_once('`'))
    {
        loc.push(Part::Name(field.0.to_owned()));
        return Issue {
            kind: "missing",
            loc,
            msg: "Field required",
        };
    }
    let (kind, msg) = classify(&loc, &description);
    Issue { kind, loc, msg }
}

fn classify(path: &[Part], description: &str) -> (&'static str, &'static str) {
    if matches!(path.last(), Some(Part::Name(key)) if key == "active" || key == "primary") {
        return (
            "bool_parsing",
            "Input should be a valid boolean, unable to interpret input",
        );
    }
    if description.contains("expected a sequence") {
        return ("list_type", "Input should be a valid list");
    }
    if description.contains("expected a string") {
        return ("string_type", "Input should be a valid string");
    }
    ("value_error", "Invalid SCIM user field")
}
