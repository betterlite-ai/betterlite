use std::collections::BTreeMap;
use std::str::Utf8Error;

use secrecy::{ExposeSecret as _, SecretString};
use serde::Deserialize;
use serde::de::IgnoredAny;
use thiserror::Error;

use crate::azure_client_secret::ClientSecretError;
use crate::azure_client_secret::authority::Authority;
use crate::azure_client_secret::token::decode_client_secret_token;
use crate::azure_client_secret::transport::{Clock, HttpMethod};

use super::decode_identity;
use super::record::{self, AuthenticationRecord, RecordError};
use super::transport::{GrantReply, HttpRequest, Transport};
use super::{DEFAULT_SCOPE, UsernamePasswordError, UsernamePasswordInput, scope};

#[derive(Debug, Clone, Deserialize)]
pub struct IdentityClaims {
    pub aud: Option<String>,
    pub iss: Option<String>,
    pub sub: Option<String>,
    pub tid: Option<String>,
    pub preferred_username: Option<String>,
    pub upn: Option<String>,
}

#[derive(Debug, Clone)]
pub struct PasswordToken {
    pub access_token: SecretString,
    pub expires_in: i64,
    pub token_type: String,
    pub refresh_on: Option<i64>,
    pub refresh_in: Option<i64>,
    pub record: AuthenticationRecord,
}

#[derive(Debug, Error)]
pub enum PasswordTokenError {
    #[error("HTTP Error: {0}")]
    Http(u16),
    #[error("unsupported token response media type")]
    UnsupportedMediaType,
    #[error("the token response does not use its declared charset")]
    Charset,
    #[error("the token response is not UTF-8")]
    Utf8(#[source] Utf8Error),
    #[error("the token response is not JSON")]
    Json(#[source] serde_json::Error),
    #[error("the token response has the wrong shape")]
    Shape(#[source] serde_json::Error),
    #[error("{}", description.as_deref().or(code.as_deref()).unwrap_or("the OAuth error is not text"))]
    OAuth {
        description: Option<String>,
        code: Option<String>,
    },
    #[error("{message}")]
    AccessTokenMissing { message: String },
    #[error("the identity token has no payload")]
    MissingPayload,
    #[error("the identity token payload is not base64")]
    Encoding(#[from] base64::DecodeError),
    #[error("the identity token audience does not include this client")]
    Audience,
    #[error("the token response field {field} has the wrong type")]
    FieldType { field: &'static str },
    #[error("Failed to build AuthenticationRecord from unexpected identity token")]
    Record(#[source] RecordError),
    #[error(transparent)]
    Shared(#[from] ClientSecretError),
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct AccessEnvelope {
    access_token: TextField,
    error: TextField,
    error_description: TextField,
    id_token: TextField,
    client_info: TextField,
}

#[derive(Deserialize)]
struct ClaimsEnvelope<Claims> {
    id_token_claims: Option<Claims>,
}

#[derive(Default, Deserialize)]
#[serde(untagged)]
enum TextField {
    Text(SecretString),
    Service {
        code: String,
    },
    Other(IgnoredAny),
    #[default]
    #[serde(skip)]
    Missing,
}

impl TextField {
    fn value(&self, field: &'static str) -> Result<Option<&str>, PasswordTokenError> {
        match self {
            Self::Text(text) => Ok(Some(text.expose_secret())),
            Self::Missing => Ok(None),
            Self::Other(_) | Self::Service { .. } => Err(PasswordTokenError::FieldType { field }),
        }
    }

    fn into_text(self, service_code: bool) -> Option<String> {
        match self {
            Self::Text(text) => Some(text.expose_secret().to_owned()),
            Self::Service { code } => service_code.then_some(code),
            Self::Other(_) | Self::Missing => None,
        }
    }
}

#[derive(Deserialize)]
struct RealmEnvelope {
    account_type: Option<String>,
}

fn missing_token(envelope: AccessEnvelope, attached: bool) -> PasswordTokenError {
    let detail = envelope
        .error_description
        .into_text(false)
        .filter(|text| !text.is_empty());
    if matches!(envelope.error, TextField::Missing) {
        return PasswordTokenError::AccessTokenMissing {
            message: detail
                .unwrap_or_else(|| "the token response is missing access_token".to_owned()),
        };
    }
    PasswordTokenError::OAuth {
        description: detail,
        code: envelope.error.into_text(attached),
    }
}

fn identity_claims(
    bytes: &[u8],
    envelope: &AccessEnvelope,
    client_id: &str,
    now: i64,
) -> Result<Option<IdentityClaims>, PasswordTokenError> {
    let Some(raw) = envelope.id_token.value("id_token")? else {
        if matches!(envelope.access_token, TextField::Missing) {
            return Ok(None);
        }
        let supplied: ClaimsEnvelope<IdentityClaims> =
            serde_json::from_slice(bytes).map_err(PasswordTokenError::Shape)?;
        return Ok(supplied.id_token_claims);
    };
    // MSAL caches the broker account before OIDC replaces the supplied claims with the ID token.
    if matches!(envelope.error, TextField::Missing)
        && matches!(envelope.client_info, TextField::Missing)
    {
        let supplied: ClaimsEnvelope<BTreeMap<String, Option<IgnoredAny>>> =
            serde_json::from_slice(bytes).map_err(PasswordTokenError::Shape)?;
        if let Some(claims) = supplied.id_token_claims
            && !claims.is_empty()
            && !claims.contains_key("sub")
        {
            return Err(PasswordTokenError::Record(RecordError::ClaimMissing {
                claim: "sub",
            }));
        }
    }
    decode_identity(raw, client_id, now).map(Some)
}

pub(super) fn decode_password_token(
    bytes: &[u8],
    client_id: &str,
    now: i64,
    attached: bool,
) -> Result<PasswordToken, PasswordTokenError> {
    let envelope: AccessEnvelope =
        serde_json::from_slice(bytes).map_err(PasswordTokenError::Json)?;
    let claims = identity_claims(bytes, &envelope, client_id, now)?;
    if envelope.access_token.value("access_token")?.is_none() {
        return Err(missing_token(envelope, attached));
    }
    // the SDK builds the authentication record before it reads the expiry, so a bare access token fails here
    let record = record::build(claims.as_ref(), envelope.client_info.value("client_info")?)
        .map_err(PasswordTokenError::Record)?;
    let token = decode_client_secret_token(bytes).map_err(PasswordTokenError::Shared)?;
    Ok(PasswordToken {
        access_token: token.access_token,
        expires_in: token.expires_in,
        token_type: token.token_type,
        refresh_on: token.refresh_on,
        refresh_in: token.refresh_in,
        record,
    })
}

// MSAL drops a falsy form value, so an empty client id, username or password leaves its field out
fn password_form(input: &UsernamePasswordInput, scope: &str) -> Vec<(String, String)> {
    [
        ("client_id", input.client_id.as_str()),
        ("grant_type", "password"),
        ("client_info", "1"),
        ("username", input.username.as_str()),
        ("password", input.password.expose_secret()),
        ("scope", scope),
    ]
    .into_iter()
    .filter(|(_name, value)| !value.is_empty())
    .map(|(name, value)| (name.to_owned(), value.to_owned()))
    .collect()
}

// MSAL asks the user realm endpoint before every password grant; a 404 means the host has none, so the account is managed
fn reject_federated(
    transport: &dyn Transport,
    instance: &str,
    username: &str,
) -> Result<(), UsernamePasswordError> {
    let request = HttpRequest {
        method: HttpMethod::Get,
        url: format!("https://{instance}/common/userrealm/{username}?api-version=1.0"),
        query: Vec::new(),
        headers: vec![("Accept".to_owned(), "application/json".to_owned())],
        form: Vec::new(),
    };
    let reply = transport
        .send(&request)
        .map_err(|source| UsernamePasswordError::Transport { source })?;
    if reply.status == 404 {
        return Ok(());
    }
    if reply.status >= 400 {
        return Err(UsernamePasswordError::Authentication {
            status: reply.status,
            sdk_status: None,
            source: PasswordTokenError::Http(reply.status),
        });
    }
    let realm: RealmEnvelope = serde_json::from_slice(reply.body.expose_secret().as_bytes())
        .map_err(UsernamePasswordError::Realm)?;
    if realm.account_type.as_deref() == Some("Federated") {
        return Err(UsernamePasswordError::FederatedAccount);
    }
    Ok(())
}

pub(super) fn request_grant(
    transport: &dyn Transport,
    authority: &Authority,
    input: &UsernamePasswordInput,
    clock: &dyn Clock,
) -> Result<GrantReply, UsernamePasswordError> {
    let decorated = scope::decorate(input.scope.as_deref().unwrap_or(DEFAULT_SCOPE))?;
    reject_federated(transport, &authority.instance, &input.username)?;
    let request = HttpRequest {
        method: HttpMethod::Post,
        url: authority.token_endpoint.clone(),
        query: Vec::new(),
        headers: vec![("Accept".to_owned(), "application/json".to_owned())],
        form: password_form(input, &decorated),
    };
    transport
        .send_grant(&request, clock)
        .map_err(|source| UsernamePasswordError::Transport { source })
}

pub fn request_token(
    transport: &dyn Transport,
    authority: &Authority,
    input: &UsernamePasswordInput,
) -> Result<PasswordToken, UsernamePasswordError> {
    let clock = transport.clock();
    let reply = request_grant(transport, authority, input, clock)?;
    reply.decode(&input.client_id, clock.now_unix_seconds())
}
