use axum::Json;
use axum::extract::{FromRequest, Request};
use axum::http::StatusCode;
use axum::response::{IntoResponse as _, Response};
use secrecy::SecretString;
use serde::de::IgnoredAny;
use serde::{Deserialize, Serialize};

use super::error::Detail;

#[derive(Deserialize)]
pub(super) struct Invite {
    pub(super) invite_link: Option<String>,
}

#[derive(Serialize)]
pub(super) struct Issue {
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

pub(super) struct Claim {
    pub(super) invitation_link: String,
    pub(super) user_id: String,
    pub(super) password: SecretString,
}

impl<S: Send + Sync> FromRequest<S> for Claim {
    type Rejection = Response;

    async fn from_request(request: Request, state: &S) -> Result<Self, Response> {
        let fields = match Json::<Fields>::from_request(request, state).await {
            Ok(Json(fields)) => fields,
            Err(error) if error.status() == StatusCode::PAYLOAD_TOO_LARGE => {
                return Err(error.into_response());
            }
            Err(_) => {
                let issue = Issue {
                    kind: "json_invalid",
                    loc: vec!["body"],
                    msg: "JSON decode error",
                };
                return Err((
                    StatusCode::UNPROCESSABLE_ENTITY,
                    Json(Detail {
                        detail: vec![issue],
                    }),
                )
                    .into_response());
            }
        };
        let mut detail = Vec::new();
        let link = fields.invitation_link.read("invitation_link", &mut detail);
        let id = fields.user_id.read("user_id", &mut detail);
        let secret = fields.password.read("password", &mut detail);
        match (link, id, secret) {
            (Some(invitation_link), Some(user_id), Some(password)) => Ok(Self {
                invitation_link,
                user_id,
                password,
            }),
            _ => Err((StatusCode::UNPROCESSABLE_ENTITY, Json(Detail { detail })).into_response()),
        }
    }
}
