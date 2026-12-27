mod fields;
mod keys;
mod tests;

use std::fmt::{self, Debug, Display, Formatter};

use axum::Json;
use axum::body::{Body, Bytes};
use axum::extract::{FromRequest as _, Request};
use axum::http::StatusCode;
use axum::http::request::Parts;
use axum::middleware::Next;
use axum::response::{IntoResponse as _, Response};
use betterlite_config::sections::mcp_env_values::StdioPolicy;
use betterlite_db::mcp_stored_contracts::MAX_STORED_DEPTH;
use betterlite_error::envelope::DetailBody;
use betterlite_mcp::server_payload::RequestError;
use betterlite_mcp::server_payload::request::UpdateMCPServerRequest;
use betterlite_prompts::arguments::json::Json as RequestJson;
use betterlite_server_base::json_body::{BodyError, decode_body};
use serde::Serialize;
use serde_ignored::Path;
use serde_json::Deserializer;
use serde_json::value::RawValue;
use serde_path_to_error::{Segment, Track};
use thiserror::Error;

#[derive(Clone, Debug, Serialize)]
#[serde(untagged)]
pub enum Location {
    Field(String),
    Index(usize),
}

#[derive(Clone, Copy, Debug, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum IssueKind {
    Missing,
    ValueError,
    ModelAttributesType,
    DictType,
    ListType,
    StringType,
    Enum,
    LiteralError,
    BoolType,
    BoolParsing,
    IntType,
    IntParsing,
    IntParsingSize,
    IntFromFloat,
    FloatType,
    FloatParsing,
}

#[derive(Serialize)]
struct Issue {
    #[serde(rename = "type")]
    kind: IssueKind,
    loc: Vec<Location>,
    msg: String,
}

#[derive(Error)]
pub enum UpdateError {
    #[error("Invalid MCP server update body")]
    Body(#[from] BodyError),
    #[error("Invalid MCP server update")]
    Model(#[source] RequestError),
    #[error("Unsupported MCP protocol version")]
    Protocol(#[source] serde_json::Error),
    #[error("Invalid MCP server update field")]
    Invalid {
        kind: IssueKind,
        loc: Vec<Location>,
        #[source]
        source: serde_json::Error,
    },
    #[error("Expected an object in MCP server update")]
    Positional { kind: IssueKind, loc: Vec<Location> },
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
        let (kind, loc) = match self {
            Self::Body(error) => return error.into_response(),
            Self::Model(_) => return BodyError::value_error(&["body"], message).into_response(),
            Self::Protocol(_) => return protocol_issues(&message),
            Self::Invalid { kind, loc, .. } | Self::Positional { kind, loc } => (kind, loc),
            Self::Unsupported { loc } | Self::Duplicate { loc } | Self::TooDeep { loc } => {
                (IssueKind::ValueError, loc)
            }
        };
        let msg = if matches!(kind, IssueKind::Missing) {
            "Field required".to_owned()
        } else if let Some(Location::Field(field)) = loc.last() {
            format!("{message}: {field}")
        } else {
            message
        };
        let issue = Issue { kind, loc, msg };
        let body = DetailBody { detail: [issue] };
        (StatusCode::UNPROCESSABLE_ENTITY, Json(body)).into_response()
    }
}

fn protocol_issues(message: &str) -> Response {
    let detail = [
        "literal['2024-11-05','2025-03-26','2025-06-18','2025-11-25']",
        "literal['auto']",
    ]
    .map(|choice| Issue {
        kind: IssueKind::LiteralError,
        loc: vec![
            Location::Field("body".to_owned()),
            Location::Field("mcp_info".to_owned()),
            Location::Field(choice.to_owned()),
        ],
        msg: message.to_owned(),
    });
    let body = DetailBody { detail };
    (StatusCode::UNPROCESSABLE_ENTITY, Json(body)).into_response()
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

pub fn validate_update_fields(bytes: &[u8], stdio: &StdioPolicy) -> Result<(), UpdateError> {
    let raw: Box<RawValue> = decode_body(bytes)?;
    let mut loc = vec![Location::Field("body".to_owned())];
    keys::check(&raw, &mut loc, MAX_STORED_DEPTH)?;
    let value: RequestJson = decode_body(bytes)?;
    // Model checks run before field checks. Decode shape errors again to track their locations.
    let model = UpdateMCPServerRequest::from_value(&value, stdio).map(drop);
    if let Err(source @ RequestError::Value(_)) = model {
        return Err(UpdateError::Model(source));
    }
    if let Some(fields) = value.as_object() {
        fields::check_objects(fields)?;
    }
    let mut decoder = Deserializer::from_str(raw.get());
    let mut track = Track::new();
    let tracked = serde_path_to_error::Deserializer::new(&mut decoder, &mut track);
    let mut unsupported = None;
    let _payload: UpdateMCPServerRequest = serde_ignored::deserialize(tracked, |path| {
        unsupported.get_or_insert_with(|| ignored_location(&path));
    })
    .map_err(|source| fields::typed_failure(invalid_location(track), source, value.as_object()))?;
    if let Some(location) = unsupported {
        return Err(UpdateError::Unsupported { loc: location });
    }
    model.map_err(UpdateError::Model)
}

// The handler maps every store error to a generic 500, so name unsupported fields at the body boundary.
pub(super) async fn check_update_fields(
    request: Request,
    next: Next,
    stdio: &StdioPolicy,
) -> Response {
    let (parts, bytes) = match <(Parts, Bytes)>::from_request(request, &()).await {
        Ok(buffered) => buffered,
        Err(response) => return response,
    };
    if let Err(error) = validate_update_fields(&bytes, stdio) {
        return error.into_response();
    }
    next.run(Request::from_parts(parts, Body::from(bytes)))
        .await
}
