use axum::Json;
use axum::body::Bytes;
use axum::extract::{FromRequest, Request};
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use betterlite_error::envelope::DetailBody;
use secrecy::SecretString;
use serde::de::IgnoredAny;
use serde::{Deserialize, Serialize};

use crate::proxy_request_contracts::reads_as_json;

#[derive(Deserialize)]
pub(super) struct Invite {
    pub(super) invite_link: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct Issue {
    #[serde(rename = "type")]
    pub(super) kind: &'static str,
    pub(super) loc: Vec<&'static str>,
    pub(super) msg: &'static str,
}

#[derive(Default, Deserialize)]
#[serde(untagged)]
enum Field<T> {
    Text(T),
    Invalid(IgnoredAny),
    #[default]
    #[serde(skip)]
    Missing,
}

impl<T> Field<T> {
    fn read(self, name: &'static str, issues: &mut Vec<Issue>) -> Option<T> {
        let (kind, msg) = match self {
            Self::Text(value) => return Some(value),
            Self::Missing => ("missing", "Field required"),
            Self::Invalid(_) => ("string_type", "Input should be a valid string"),
        };
        issues.push(Issue {
            kind,
            loc: vec!["body", name],
            msg,
        });
        None
    }
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct Fields {
    invitation_link: Field<String>,
    user_id: Field<String>,
    password: Field<SecretString>,
}

#[derive(Debug)]
pub struct Claim {
    pub(super) invitation_link: String,
    pub(super) user_id: String,
    pub(super) password: SecretString,
}

// Serde accepts positional arrays for structs, but InvitationClaim requires a JSON object.
pub fn decode_claim(
    content_type: Option<&HeaderValue>,
    bytes: &[u8],
) -> Result<Claim, DecodeError> {
    if !reads_as_json(content_type) || !bytes.trim_ascii_start().starts_with(b"{") {
        return Err(DecodeError::Object);
    }
    let fields: Fields = serde_json::from_slice(bytes)?;
    let mut issues = Vec::new();
    let link = fields.invitation_link.read("invitation_link", &mut issues);
    let id = fields.user_id.read("user_id", &mut issues);
    let secret = fields.password.read("password", &mut issues);
    match (link, id, secret) {
        (Some(invitation_link), Some(user_id), Some(password)) => Ok(Claim {
            invitation_link,
            user_id,
            password,
        }),
        _ => Err(DecodeError::Fields(issues)),
    }
}

#[derive(Debug, thiserror::Error)]
pub enum DecodeError {
    #[error("expected a JSON object")]
    Object,
    #[error("malformed claim")]
    Json(#[from] serde_json::Error),
    #[error("invalid claim fields")]
    Fields(Vec<Issue>),
}

impl IntoResponse for DecodeError {
    fn into_response(self) -> Response {
        let detail = match self {
            Self::Fields(issues) => issues,
            Self::Object | Self::Json(_) => vec![Issue {
                kind: "json_invalid",
                loc: vec!["body"],
                msg: "JSON decode error",
            }],
        };
        (
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(DetailBody { detail }),
        )
            .into_response()
    }
}

impl<S: Send + Sync> FromRequest<S> for Claim {
    type Rejection = Response;

    async fn from_request(mut req: Request, state: &S) -> Result<Self, Response> {
        let content_type = req.headers_mut().remove(header::CONTENT_TYPE);
        let bytes = Bytes::from_request(req, state)
            .await
            .map_err(IntoResponse::into_response)?;
        decode_claim(content_type.as_ref(), &bytes).map_err(IntoResponse::into_response)
    }
}
