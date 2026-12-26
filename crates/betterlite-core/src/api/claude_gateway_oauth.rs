use crate::api::request_form::values::{FormParts, PartValue};
use http::StatusCode;
use secrecy::{ExposeSecret as _, SecretString};
use serde::Serialize;
use thiserror::Error;

const DEVICE: &str = "urn:ietf:params:oauth:grant-type:device_code";
const REFRESH: &str = "refresh_token";
pub const GRANTS: [&str; 2] = [DEVICE, REFRESH];

#[derive(Serialize)]
pub struct Metadata {
    pub issuer: String,
    pub device_authorization_endpoint: String,
    pub token_endpoint: String,
    pub grant_types_supported: [&'static str; 2],
}

#[derive(Serialize)]
pub struct Authorization<'wire> {
    pub device_code: &'wire str,
    pub user_code: &'wire str,
    pub verification_uri: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub verification_uri_complete: Option<&'wire str>,
    pub expires_in: u32,
    pub interval: u32,
}

#[derive(Serialize)]
pub struct AccessToken<'wire> {
    pub access_token: &'wire str,
    pub expires_in: i64,
    pub token_type: &'static str,
}

#[derive(Default)]
pub struct ClaudeGatewayOauthInput {
    pub grant_type: Option<String>,
    pub device_code: Option<SecretString>,
}

impl From<FormParts> for ClaudeGatewayOauthInput {
    fn from(form: FormParts) -> Self {
        let mut input = Self::default();
        for part in form.items {
            let text = match part.value {
                PartValue::Text(value) => Some(value),
                PartValue::Upload(_) => None,
            };
            match part.name.as_str() {
                "grant_type" => input.grant_type = text,
                "device_code" => input.device_code = text.map(SecretString::from),
                _ => {}
            }
        }
        input
    }
}

pub struct ClaudeGatewayOauthResult {
    pub login_id: String,
    pub poll_secret: SecretString,
}

impl ClaudeGatewayOauthInput {
    pub fn grant(self) -> Result<ClaudeGatewayOauthResult, Rejection> {
        match self.grant_type.as_deref() {
            Some(DEVICE) => {}
            Some(REFRESH) => return Err(Rejection::Refresh),
            other => return Err(Rejection::Unsupported(other.unwrap_or("None").to_owned())),
        }
        let code = self.device_code.ok_or(Rejection::MissingCode)?;
        if code.expose_secret().is_empty() {
            return Err(Rejection::MissingCode);
        }
        let (login_id, secret) = code
            .expose_secret()
            .split_once('.')
            .ok_or(Rejection::Expired)?;
        Ok(ClaudeGatewayOauthResult {
            login_id: login_id.to_owned(),
            poll_secret: SecretString::from(secret),
        })
    }
}

#[derive(Debug, Error)]
pub enum Rejection {
    #[error("not_found")]
    Disabled,
    #[error("This gateway does not issue refresh tokens; sign in again")]
    Refresh,
    #[error("Unsupported grant_type: {0}")]
    Unsupported(String),
    #[error("device_code is required")]
    MissingCode,
    #[error("expired_token")]
    Expired,
    #[error("authorization_pending")]
    Pending,
    #[error("The login session is malformed; sign in again")]
    Malformed,
    #[error("Could not resolve the model grants for team {0}; sign in again")]
    UnknownTeam(String),
}

#[derive(Serialize)]
pub struct ErrorBody {
    error: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    error_description: Option<String>,
}

impl Rejection {
    #[must_use]
    pub fn response(&self) -> (StatusCode, ErrorBody) {
        let status = match self {
            Self::Disabled => StatusCode::NOT_FOUND,
            Self::Refresh => StatusCode::UNAUTHORIZED,
            Self::Expired
            | Self::Pending
            | Self::MissingCode
            | Self::Unsupported(_)
            | Self::Malformed
            | Self::UnknownTeam(_) => StatusCode::BAD_REQUEST,
        };
        let (error, error_description) = match self {
            Self::Disabled => ("not_found", None),
            Self::Expired => ("expired_token", None),
            Self::Pending => ("authorization_pending", None),
            Self::MissingCode => ("invalid_request", Some(self.to_string())),
            Self::Unsupported(_) => ("unsupported_grant_type", Some(self.to_string())),
            Self::Refresh | Self::Malformed | Self::UnknownTeam(_) => {
                ("invalid_grant", Some(self.to_string()))
            }
        };
        (
            status,
            ErrorBody {
                error,
                error_description,
            },
        )
    }
}
