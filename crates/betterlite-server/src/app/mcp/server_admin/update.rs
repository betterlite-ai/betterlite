mod fields;
mod keys;
mod scalar;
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
use betterlite_server_base::error_body::json_error;
use betterlite_server_base::json_body::{BodyError, decode_body};
use serde::Serialize;
use serde_ignored::Path;
use serde_json::Deserializer;
use serde_json::value::RawValue;
use thiserror::Error;

#[derive(Clone, Debug, Serialize)]
#[serde(untagged)]
pub enum Location {
    Field(String),
    Index(usize),
}

#[derive(Clone, Copy, Debug, Error, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum IssueKind {
    #[error("Field required")]
    Missing,
    #[error("Invalid MCP server update field")]
    ValueError,
    #[error("Input should be a valid dictionary or object to extract fields from")]
    ModelAttributesType,
    #[error("Input should be a valid dictionary")]
    DictType,
    #[error("Input should be a valid list")]
    ListType,
    #[error("Input should be a valid string")]
    StringType,
    #[error("Input should be 'global' or 'user'")]
    Enum,
    #[serde(rename = "literal_error")]
    #[error(
        "Input should be <MCPTransport.sse: 'sse'>, <MCPTransport.http: 'http'> or <MCPTransport.stdio: 'stdio'>"
    )]
    Transport,
    #[serde(rename = "literal_error")]
    #[error(
        "Input should be <MCPAuth.none: 'none'>, <MCPAuth.api_key: 'api_key'>, <MCPAuth.bearer_token: 'bearer_token'>, <MCPAuth.basic: 'basic'>, <MCPAuth.authorization: 'authorization'>, <MCPAuth.oauth2: 'oauth2'>, <MCPAuth.aws_sigv4: 'aws_sigv4'>, <MCPAuth.token: 'token'>, <MCPAuth.oauth2_token_exchange: 'oauth2_token_exchange'>, <MCPAuth.oauth2_id_jag: 'oauth2_id_jag'>, <MCPAuth.true_passthrough: 'true_passthrough'> or <MCPAuth.oauth_delegate: 'oauth_delegate'>"
    )]
    Auth,
    #[serde(rename = "literal_error")]
    #[error("Input should be 'client_credentials' or 'authorization_code'")]
    Flow,
    #[serde(rename = "literal_error")]
    #[error("Input should be 'client_secret_basic' or 'client_secret_post'")]
    Method,
    #[serde(rename = "literal_error")]
    #[error("Input should be '2024-11-05', '2025-03-26', '2025-06-18' or '2025-11-25'")]
    Legacy,
    #[serde(rename = "literal_error")]
    #[error("Input should be 'auto'")]
    Auto,
    #[error("Input should be a valid boolean")]
    BoolType,
    #[error("Input should be a valid boolean, unable to interpret input")]
    BoolParsing,
    #[error("Input should be a valid integer")]
    IntType,
    #[error("Input should be a valid integer, unable to parse string as an integer")]
    IntParsing,
    #[error("Unable to parse input string as an integer, exceeded maximum size")]
    IntParsingSize,
    #[error("Input should be a valid integer, got a number with a fractional part")]
    IntFromFloat,
    #[error("Input should be a finite number")]
    FiniteNumber,
    #[error("Input should be a valid number")]
    FloatType,
    #[error("Input should be a valid number, unable to parse string as a number")]
    FloatParsing,
}

#[derive(Serialize)]
pub struct Issue {
    #[serde(rename = "type")]
    kind: IssueKind,
    loc: Vec<Location>,
    msg: String,
}

#[derive(Error)]
pub enum UpdateError {
    #[error("Invalid MCP server update body")]
    Body(#[from] BodyError),
    #[error("There was an error parsing the body")]
    IntegerTooLong,
    #[error("Invalid MCP server update")]
    Model(#[source] RequestError),
    #[error("Invalid MCP server update field")]
    Fields {
        detail: Vec<Issue>,
        #[source]
        source: Option<serde_json::Error>,
    },
    #[error("Invalid MCP server update field")]
    Invalid {
        kind: IssueKind,
        loc: Vec<Location>,
        #[source]
        source: serde_json::Error,
    },
    #[error("Cannot encode MCP server update")]
    Encoding(#[source] serde_json::Error),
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
            Self::IntegerTooLong => {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(DetailBody { detail: message }),
                )
                    .into_response();
            }
            Self::Model(_) => return BodyError::value_error(&["body"], message).into_response(),
            Self::Encoding(_) => {
                return json_error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Internal server error",
                    "internal_server_error",
                    "500",
                );
            }
            Self::Fields { detail, .. } => return validation_response(detail),
            Self::Invalid { kind, loc, .. } => (kind, loc),
            Self::Unsupported { loc } | Self::Duplicate { loc } | Self::TooDeep { loc } => {
                (IssueKind::ValueError, loc)
            }
        };
        let msg = if let Some(Location::Field(field)) = loc.last() {
            format!("{message}: {field}")
        } else {
            message
        };
        validation_response(vec![Issue { kind, loc, msg }])
    }
}

fn validation_response(detail: Vec<Issue>) -> Response {
    (
        StatusCode::UNPROCESSABLE_ENTITY,
        Json(DetailBody { detail }),
    )
        .into_response()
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

pub fn validate_update_fields(bytes: &[u8], stdio: &StdioPolicy) -> Result<Vec<u8>, UpdateError> {
    let raw: Box<RawValue> = decode_body(bytes)?;
    let mut loc = vec![Location::Field("body".to_owned())];
    keys::check(&raw, &mut loc, MAX_STORED_DEPTH)?;
    let mut value: RequestJson = decode_body(bytes)?;
    // Before-model validators see the original values, including uncoerced flags.
    let source = match UpdateMCPServerRequest::from_value(&value, stdio) {
        Err(error @ RequestError::Value(_)) => return Err(UpdateError::Model(error)),
        Err(RequestError::Shape(error)) => Some(error),
        Ok(_) => None,
    };
    let detail = fields::validate(&mut value, loc);
    if !detail.is_empty() {
        return Err(UpdateError::Fields { detail, source });
    }
    // Preserve the supplied keys for partial updates. Serializing the typed model would add defaults.
    let normalized = serde_json::to_vec(&value).map_err(UpdateError::Encoding)?;
    let mut decoder = Deserializer::from_slice(&normalized);
    let mut unsupported = None;
    let _payload: UpdateMCPServerRequest = serde_ignored::deserialize(&mut decoder, |path| {
        unsupported.get_or_insert_with(|| ignored_location(&path));
    })
    .map_err(UpdateError::Encoding)?;
    if let Some(location) = unsupported {
        return Err(UpdateError::Unsupported { loc: location });
    }
    Ok(normalized)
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
    match validate_update_fields(&bytes, stdio) {
        Ok(body) => next.run(Request::from_parts(parts, Body::from(body))).await,
        Err(error) => error.into_response(),
    }
}
