use std::slice;

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD_INDIFFERENT;
use secrecy::{ExposeSecret as _, SecretString};
use serde::Deserialize;
use serde::de::IgnoredAny;
use thiserror::Error;

use crate::azure_client_secret::ClientSecretError;
use crate::azure_client_secret::authority::Authority;
use crate::azure_client_secret::token::decode_client_secret_token;
use crate::azure_client_secret::transport::HttpMethod;

use super::record::{self, AuthenticationRecord, RecordError};
use super::transport::{HttpRequest, Transport};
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
    pub(super) identity_times: Option<IdentityTimes>,
}

#[derive(Debug, Error)]
pub enum PasswordTokenError {
    #[error("HTTP Error: {0}")]
    Http(u16),
    #[error("unsupported token response media type")]
    UnsupportedMediaType,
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
struct ClaimsEnvelope {
    id_token_claims: Option<IdentityClaims>,
}

#[derive(Default, Deserialize)]
#[serde(untagged)]
enum TextField {
    Text(SecretString),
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
            Self::Other(_) => Err(PasswordTokenError::FieldType { field }),
        }
    }

    fn into_text(self) -> Option<String> {
        match self {
            Self::Text(text) => Some(text.expose_secret().to_owned()),
            Self::Other(_) | Self::Missing => None,
        }
    }
}

#[derive(Deserialize)]
struct RealmEnvelope {
    account_type: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub(super) struct IdentityTimes {
    pub(super) exp: i64,
    pub(super) nbf: Option<i64>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Audience {
    One(String),
    Many(Vec<String>),
}

#[derive(Deserialize)]
struct RawIdentity {
    aud: Audience,
    #[serde(flatten)]
    claims: IdentityClaims,
    #[serde(flatten)]
    times: IdentityTimes,
}

fn decode_identity(raw: &str, client_id: &str) -> Result<RawIdentity, PasswordTokenError> {
    // MSAL relies on the direct TLS exchange with the token endpoint and decodes only the payload.
    let payload = raw
        .split('.')
        .nth(1)
        .ok_or(PasswordTokenError::MissingPayload)?;
    let decoded = URL_SAFE_NO_PAD_INDIFFERENT.decode(payload)?;
    let mut identity: RawIdentity =
        serde_json::from_slice(&decoded).map_err(PasswordTokenError::Shape)?;
    let audiences = match &identity.aud {
        Audience::One(value) => slice::from_ref(value),
        Audience::Many(values) => values.as_slice(),
    };
    let matched = audiences
        .iter()
        .find(|value| client_id.is_empty() || value.as_str() == client_id)
        .ok_or(PasswordTokenError::Audience)?;
    identity.claims.aud = Some(matched.clone());
    Ok(identity)
}

fn missing_token(error: TextField, description: TextField) -> PasswordTokenError {
    let detail = description.into_text().filter(|text| !text.is_empty());
    if matches!(error, TextField::Missing) {
        return PasswordTokenError::AccessTokenMissing {
            message: detail
                .unwrap_or_else(|| "the token response is missing access_token".to_owned()),
        };
    }
    PasswordTokenError::OAuth {
        description: detail,
        code: error.into_text(),
    }
}

pub fn decode_password_token(
    bytes: &[u8],
    client_id: &str,
) -> Result<PasswordToken, PasswordTokenError> {
    let envelope: AccessEnvelope =
        serde_json::from_slice(bytes).map_err(PasswordTokenError::Json)?;
    let identity = envelope
        .id_token
        .value("id_token")?
        .map(|raw| decode_identity(raw, client_id))
        .transpose()?;
    if envelope.access_token.value("access_token")?.is_none() {
        return Err(missing_token(envelope.error, envelope.error_description));
    }
    let (claims, identity_times) = match identity {
        Some(raw) => (Some(raw.claims), Some(raw.times)),
        None => {
            let supplied: ClaimsEnvelope =
                serde_json::from_slice(bytes).map_err(PasswordTokenError::Shape)?;
            (supplied.id_token_claims, None)
        }
    };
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
        identity_times,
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

pub fn request_token(
    transport: &dyn Transport,
    authority: &Authority,
    input: &UsernamePasswordInput,
) -> Result<PasswordToken, UsernamePasswordError> {
    let decorated = scope::decorate(input.scope.as_deref().unwrap_or(DEFAULT_SCOPE))?;
    reject_federated(transport, &authority.instance, &input.username)?;
    let request = HttpRequest {
        method: HttpMethod::Post,
        url: authority.token_endpoint.clone(),
        query: Vec::new(),
        headers: vec![("Accept".to_owned(), "application/json".to_owned())],
        form: password_form(input, &decorated),
    };
    let reply = transport
        .send_grant(&request)
        .map_err(|source| UsernamePasswordError::Transport { source })?;
    reply.decode(&input.client_id)
}
