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
use betterlite_db::mcp_stored_contracts::MAX_STORED_DEPTH;
use betterlite_error::envelope::DetailBody;
use betterlite_mcp::server_payload::request::UpdateMCPServerRequest;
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
    #[error("Invalid MCP server update field")]
    Invalid {
        kind: IssueKind,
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
        let (kind, loc) = match self {
            Self::Body(error) => return error.into_response(),
            Self::Invalid { kind, loc, .. } => (kind, loc),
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

fn integer_kind(reason: &str) -> IssueKind {
    // Pydantic counts the minus sign and stops at the first digit past the limit.
    const MAX_INTEGER_BYTES: usize = 4_300;
    if let Some(value) = reason.strip_prefix("invalid type: string \"") {
        if let Some(prefix) = value.get(..=MAX_INTEGER_BYTES) {
            let digits = prefix.strip_prefix('-').unwrap_or(prefix);
            if !digits.starts_with('0') && digits.bytes().all(|byte| byte.is_ascii_digit()) {
                return IssueKind::IntParsingSize;
            }
        }
        IssueKind::IntParsing
    } else if reason.starts_with("invalid type: floating point") {
        IssueKind::IntFromFloat
    } else {
        IssueKind::IntType
    }
}

fn field_kind(field: &str, source: &serde_json::Error) -> IssueKind {
    match field {
        "credentials"
        | "env"
        | "static_headers"
        | "tool_name_to_display_name"
        | "tool_name_to_description"
        | "mcp_info" => IssueKind::DictType,
        "mcp_access_groups" | "allowed_tools" | "extra_headers" | "env_vars" | "args"
        | "byok_description" => IssueKind::ListType,
        "transport" | "auth_type" | "oauth2_flow" => IssueKind::LiteralError,
        "allow_all_keys"
        | "available_on_public_internet"
        | "delegate_auth_to_upstream"
        | "oauth_passthrough"
        | "dcr_bridge"
        | "per_server_oauth_discovery"
        | "is_byok" => {
            if source.to_string().starts_with("invalid type: string") {
                IssueKind::BoolParsing
            } else {
                IssueKind::BoolType
            }
        }
        "max_concurrent_requests" => integer_kind(&source.to_string()),
        "timeout" if source.to_string().starts_with("invalid type: string") => {
            IssueKind::FloatParsing
        }
        "timeout" => IssueKind::FloatType,
        _ => IssueKind::StringType,
    }
}

// Serde reports a missing field at the enclosing object. Only append a declared field name.
fn model_issue(loc: &mut Vec<Location>, name: &str, source: &serde_json::Error) -> IssueKind {
    if source
        .to_string()
        .starts_with(&format!("missing field `{name}`"))
    {
        loc.push(Location::Field(name.to_owned()));
        IssueKind::Missing
    } else {
        IssueKind::ModelAttributesType
    }
}

fn typed_failure(mut loc: Vec<Location>, source: serde_json::Error) -> UpdateError {
    let kind = match loc.as_slice() {
        [_] => model_issue(&mut loc, "server_id", &source),
        [_, Location::Field(field)] => field_kind(field, &source),
        [_, Location::Field(list), Location::Index(_)] if list == "env_vars" => {
            model_issue(&mut loc, "name", &source)
        }
        [
            _,
            Location::Field(list),
            Location::Index(_),
            Location::Field(field),
        ] if list == "env_vars" && field == "scope" => IssueKind::Enum,
        [_, Location::Field(parent), Location::Field(field)] if parent == "credentials" => {
            match field.as_str() {
                "scopes" | "redirect_uris" => IssueKind::ListType,
                "token_endpoint_auth_method" => IssueKind::LiteralError,
                _ => IssueKind::StringType,
            }
        }
        _ => IssueKind::StringType,
    };
    UpdateError::Invalid { kind, loc, source }
}

pub fn validate_update_fields(bytes: &[u8]) -> Result<(), UpdateError> {
    let raw: Box<RawValue> = decode_body(bytes)?;
    let mut loc = vec![Location::Field("body".to_owned())];
    keys::check(&raw, &mut loc, MAX_STORED_DEPTH)?;
    let mut decoder = Deserializer::from_str(raw.get());
    let mut track = Track::new();
    let tracked = serde_path_to_error::Deserializer::new(&mut decoder, &mut track);
    let mut unsupported = None;
    let _model: UpdateMCPServerRequest = serde_ignored::deserialize(tracked, |path| {
        unsupported.get_or_insert_with(|| ignored_location(&path));
    })
    .map_err(|source| typed_failure(invalid_location(track), source))?;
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
