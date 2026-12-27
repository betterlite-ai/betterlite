mod tests;

use std::collections::BTreeSet;
use std::fmt::{self, Debug, Display, Formatter};

use axum::Json;
use axum::body::{Body, Bytes};
use axum::extract::{FromRequest as _, Request};
use axum::http::StatusCode;
use axum::http::request::Parts;
use axum::middleware::Next;
use axum::response::{IntoResponse as _, Response};
use betterlite_db::mcp_stored_contracts::MAX_STORED_DEPTH;
use betterlite_error::envelope::DetailBody;
use betterlite_mcp::server_payload::request::UpdateMCPServerRequest;
use betterlite_server_base::json_body::{BodyError, decode_body};
use serde::{Deserialize, Serialize};
use serde_ignored::Path;
use serde_json::Deserializer;
use serde_json::value::RawValue;
use serde_path_to_error::{Segment, Track};
use serde_with::{Map, serde_as};
use thiserror::Error;

#[derive(Clone, Debug, Serialize)]
#[serde(untagged)]
pub enum Location {
    Field(String),
    Index(usize),
}

#[derive(Serialize)]
struct Issue {
    #[serde(rename = "type")]
    kind: &'static str,
    loc: Vec<Location>,
    msg: String,
}

#[derive(Error)]
pub enum UpdateError {
    #[error("Invalid MCP server update body")]
    Body(#[from] BodyError),
    #[error("Invalid MCP server update field")]
    Invalid {
        loc: Vec<Location>,
        #[source]
        source: serde_json::Error,
    },
    #[error("Unsupported MCP server update field")]
    Unsupported { loc: Vec<Location> },
    #[error("MCP server update contains a duplicate field")]
    Duplicate { loc: Vec<Location> },
    #[error("MCP server update exceeds the stored depth limit")]
    TooDeep { loc: Vec<Location> },
}

// Serde's data errors can contain credential values. Only expose the category and field path.
impl Debug for UpdateError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        Display::fmt(self, formatter)
    }
}

impl IntoResponse for UpdateError {
    fn into_response(self) -> Response {
        let message = self.to_string();
        let loc = match self {
            Self::Body(error) => return error.into_response(),
            Self::Invalid { loc, .. }
            | Self::Unsupported { loc }
            | Self::Duplicate { loc }
            | Self::TooDeep { loc } => loc,
        };
        let msg = match loc.last() {
            Some(Location::Field(field)) => format!("{message}: {field}"),
            Some(Location::Index(_)) | None => message,
        };
        let issue = Issue {
            kind: "value_error",
            loc,
            msg,
        };
        let body = DetailBody { detail: [issue] };
        (StatusCode::UNPROCESSABLE_ENTITY, Json(body)).into_response()
    }
}

fn ignored_location(mut path: &Path<'_>) -> Vec<Location> {
    let mut loc = Vec::new();
    loop {
        path = match path {
            Path::Root => break,
            Path::Seq { parent, index } => {
                loc.push(Location::Index(*index));
                parent
            }
            Path::Map { parent, key } => {
                loc.push(Location::Field(key.clone()));
                parent
            }
            Path::Some { parent }
            | Path::NewtypeStruct { parent }
            | Path::NewtypeVariant { parent } => parent,
        };
    }
    loc.push(Location::Field("body".to_owned()));
    loc.reverse();
    loc
}

fn invalid_location(track: Track) -> Vec<Location> {
    let mut loc = vec![Location::Field("body".to_owned())];
    for segment in &track.path() {
        match segment {
            Segment::Seq { index } => loc.push(Location::Index(*index)),
            Segment::Map { key } => loc.push(Location::Field(key.clone())),
            Segment::Enum { .. } | Segment::Unknown => {}
        }
    }
    loc
}

// Keep entries in input order until duplicate keys have been checked, including escaped spellings.
#[serde_as]
#[derive(Deserialize)]
struct Entries<'input>(
    #[serde_as(as = "Map<_, _>")]
    #[serde(borrow)]
    Vec<(String, &'input RawValue)>,
);

fn check_keys(raw: &RawValue, loc: &mut Vec<Location>, depth: usize) -> Result<(), UpdateError> {
    let text = raw.get();
    if !matches!(text.as_bytes().first(), Some(b'{' | b'[')) {
        return Ok(());
    }
    let remaining = depth
        .checked_sub(1)
        .ok_or_else(|| UpdateError::TooDeep { loc: loc.clone() })?;
    let invalid = |source| UpdateError::Invalid {
        loc: loc.clone(),
        source,
    };
    if text.starts_with('{') {
        let entries: Entries<'_> = serde_json::from_str(text).map_err(invalid)?;
        let mut seen = BTreeSet::new();
        for (key, value) in &entries.0 {
            loc.push(Location::Field(key.clone()));
            if !seen.insert(key) {
                return Err(UpdateError::Duplicate { loc: loc.clone() });
            }
            check_keys(value, loc, remaining)?;
            loc.pop();
        }
    } else {
        let items: Vec<&RawValue> = serde_json::from_str(text).map_err(invalid)?;
        for (index, item) in items.into_iter().enumerate() {
            loc.push(Location::Index(index));
            check_keys(item, loc, remaining)?;
            loc.pop();
        }
    }
    Ok(())
}

pub fn validate_update_fields(bytes: &[u8]) -> Result<(), UpdateError> {
    let raw: Box<RawValue> = decode_body(bytes)?;
    let mut loc = vec![Location::Field("body".to_owned())];
    check_keys(&raw, &mut loc, MAX_STORED_DEPTH)?;
    let mut decoder = Deserializer::from_str(raw.get());
    let mut track = Track::new();
    let tracked = serde_path_to_error::Deserializer::new(&mut decoder, &mut track);
    let mut unsupported = None;
    let _model: UpdateMCPServerRequest = serde_ignored::deserialize(tracked, |path| {
        unsupported.get_or_insert_with(|| ignored_location(&path));
    })
    .map_err(|source| UpdateError::Invalid {
        loc: invalid_location(track),
        source,
    })?;
    if let Some(location) = unsupported {
        return Err(UpdateError::Unsupported { loc: location });
    }
    Ok(())
}

// The handler maps every store error to a generic 500, so name unsupported fields at the body boundary.
pub(super) async fn check_update_fields(request: Request, next: Next) -> Response {
    let (parts, bytes) = match <(Parts, Bytes)>::from_request(request, &()).await {
        Ok(buffered) => buffered,
        Err(response) => return response,
    };
    if let Err(error) = validate_update_fields(&bytes) {
        return error.into_response();
    }
    next.run(Request::from_parts(parts, Body::from(bytes)))
        .await
}
