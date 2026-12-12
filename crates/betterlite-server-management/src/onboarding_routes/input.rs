use axum::Json;
use axum::body::Bytes;
use axum::extract::{FromRequest, Request};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use mime::{APPLICATION, JSON, Mime};
use secrecy::SecretString;
use serde::de::IgnoredAny;
use serde::{Deserialize, Serialize};

use super::error::Detail;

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
pub fn decode_claim(bytes: &[u8]) -> Result<Claim, DecodeError> {
    if !bytes.trim_ascii_start().starts_with(b"{") {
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
        (StatusCode::UNPROCESSABLE_ENTITY, Json(Detail { detail })).into_response()
    }
}

impl<S: Send + Sync> FromRequest<S> for Claim {
    type Rejection = Response;

    async fn from_request(req: Request, state: &S) -> Result<Self, Response> {
        let media = req
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .and_then(|text| text.parse::<Mime>().ok());
        if !media.is_some_and(|kind| {
            kind.type_() == APPLICATION && (kind.subtype() == JSON || kind.suffix() == Some(JSON))
        }) {
            return Err(DecodeError::Object.into_response());
        }
        let bytes = Bytes::from_request(req, state)
            .await
            .map_err(IntoResponse::into_response)?;
        decode_claim(&bytes).map_err(IntoResponse::into_response)
    }
}
