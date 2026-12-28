use std::num::ParseIntError;

use secrecy::{ExposeSecret as _, SecretString};
use serde::Deserialize;
use serde::de::IgnoredAny;
use serde_with::rust::unwrap_or_skip;
use thiserror::Error;

use crate::azure_client_secret::ClientSecretError;
use crate::azure_client_secret::ClientSecretError::TokenExpiryOverflow;
use crate::azure_client_secret::authority::Authority;
use crate::azure_client_secret::token::decode_client_secret_token;
use crate::azure_client_secret::transport::{Clock, HttpMethod};

use super::record::{self, AuthenticationRecord, RecordError};
use super::transport::{HttpRequest, ReplyError, Transport};
use super::{Cached, ClaimKeys, Throttle, check_account, decode_identity};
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
    pub record: AuthenticationRecord,
}

#[derive(Debug, Error)]
pub enum PasswordTokenError {
    #[error("HTTP Error: {0}")]
    Http(u16),
    #[error("rejected token response ({}): {source}", media_type.as_deref().filter(|name| !name.trim().is_empty()).unwrap_or("missing Content-Type"))]
    RejectedReply {
        media_type: Option<String>,
        source: ReplyError,
    },
    #[error("the token response has the wrong shape")]
    Shape(#[from] serde_json::Error),
    #[error("{}", description.as_deref().or(code.as_deref()).unwrap_or("the OAuth error is not text"))]
    OAuth {
        description: Option<String>,
        code: Option<String>,
    },
    #[error("{}", message.as_deref().unwrap_or("the token response is missing access_token"))]
    AccessTokenMissing { message: Option<String> },
    #[error("invalid literal for int() with base 10: '{0}'")]
    InvalidExpiry(String, #[source] ParseIntError),
    #[error("the identity timestamp exceeds the supported range")]
    Timestamp(#[from] rust_decimal::Error),
    #[error("the identity token has no payload")]
    MissingPayload,
    #[error("the identity token payload is not base64")]
    Encoding(#[from] base64::DecodeError),
    #[error("the identity token audience does not include this client")]
    Audience,
    #[error("the token response field {field} has the wrong type")]
    FieldType { field: &'static str },
    #[error("{}", if matches!(.0, RecordError::ClaimMissing { .. }) { "'sub'" } else { "invalid client_info" })]
    Account(#[from] RecordError),
    #[error("Failed to build AuthenticationRecord from unexpected identity token")]
    Record(#[source] RecordError),
    #[error(transparent)]
    Shared(#[from] ClientSecretError),
}

#[derive(Deserialize)]
struct AccessEnvelope {
    access_token: Option<TextField<SecretString>>,
    expires_in: Option<TextField>,
    #[serde(default, with = "unwrap_or_skip")]
    error: Option<TextField>,
    error_description: Option<TextField>,
    #[serde(default, with = "unwrap_or_skip")]
    id_token: Option<SecretString>,
}

#[derive(Default, Deserialize)]
struct ClaimsEnvelope<Claims = IdentityClaims> {
    id_token_claims: Option<Claims>,
    client_info: Option<String>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum TextField<T = String> {
    Text(T),
    Service { code: String },
    Other(IgnoredAny),
}

impl TextField {
    fn into_text(self, attached: bool) -> Option<String> {
        match self {
            Self::Text(text) => Some(text),
            Self::Other(_ignored) => None,
            Self::Service { code } => attached.then_some(code),
        }
    }
}

#[derive(Deserialize)]
struct RealmEnvelope {
    account_type: Option<String>,
}

fn identity_claims(
    bytes: &[u8],
    envelope: &AccessEnvelope,
    client_id: &str,
    now: i64,
) -> Result<ClaimsEnvelope, PasswordTokenError> {
    let raw = envelope.id_token.as_ref();
    let decode = |token: &SecretString| decode_identity(token.expose_secret(), client_id, now);
    let supplied: ClaimsEnvelope<ClaimKeys> =
        if envelope.error.is_none() || envelope.access_token.is_some() {
            serde_json::from_slice(bytes)?
        } else {
            ClaimsEnvelope::default()
        };
    if envelope.error.is_none() {
        let subject = match (supplied.id_token_claims, raw) {
            (Some(claims), _) if !claims.is_empty() => claims.contains_key("sub"),
            (_, Some(token)) => decode(token)?.sub.is_some(),
            (_, None) => true,
        };
        check_account(supplied.client_info.as_deref(), subject)?;
        if envelope.access_token.is_some()
            && let Some(TextField::Text(value)) = &envelope.expires_in
            && let Err(source) = value.parse::<i64>()
        {
            return Err(PasswordTokenError::InvalidExpiry(value.clone(), source));
        }
    }
    if raw.is_none() && envelope.access_token.is_some() {
        return Ok(serde_json::from_slice(bytes)?);
    }
    Ok(ClaimsEnvelope {
        id_token_claims: raw.map(decode).transpose()?,
        client_info: supplied.client_info,
    })
}

pub(super) fn decode_password_token(
    bytes: &[u8],
    client_id: &str,
    now: i64,
    attached: bool,
) -> Result<PasswordToken, PasswordTokenError> {
    let envelope: AccessEnvelope = serde_json::from_slice(bytes)?;
    let claims = identity_claims(bytes, &envelope, client_id, now)?;
    let access_token = match envelope.access_token {
        Some(TextField::Text(token)) => token,
        Some(TextField::Other(_) | TextField::Service { .. }) => {
            return Err(PasswordTokenError::FieldType {
                field: "access_token",
            });
        }
        None => {
            let detail = envelope
                .error_description
                .and_then(|field| field.into_text(false));
            let message = detail.filter(|text| !text.is_empty());
            let Some(error) = envelope.error else {
                return Err(PasswordTokenError::AccessTokenMissing { message });
            };
            return Err(PasswordTokenError::OAuth {
                description: message,
                code: error.into_text(attached),
            });
        }
    };
    // the SDK builds the authentication record before it reads the expiry, so a bare access token fails here
    let record = record::build(
        claims.id_token_claims.as_ref(),
        claims.client_info.as_deref(),
    )
    .map_err(PasswordTokenError::Record)?;
    let mut token = decode_client_secret_token(bytes)?;
    if let Some(delay) = token.refresh_in {
        token.refresh_on = Some(now.checked_add(delay).ok_or(TokenExpiryOverflow)?);
    }
    Ok(PasswordToken {
        access_token,
        expires_in: token.expires_in,
        token_type: token.token_type,
        refresh_on: token.refresh_on,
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

fn reject_federated(
    transport: &dyn Transport,
    instance: &str,
    username: &str,
    throttle: &mut Throttle,
    clock: &dyn Clock,
) -> Result<(), UsernamePasswordError> {
    let request = HttpRequest {
        method: HttpMethod::Get,
        url: format!("https://{instance}/common/userrealm/{username}?api-version=1.0"),
        query: Vec::new(),
        headers: vec![("Accept".to_owned(), "application/json".to_owned())],
        form: Vec::new(),
    };
    let federated = UsernamePasswordError::FederatedAccount;
    for (_, entry) in &throttle.0 {
        if let Cached::Realm(url, blocked) = entry
            && (url == instance || *url == request.url)
        {
            return (!*blocked).then_some(()).ok_or(federated);
        }
    }
    let reply = transport.send(&request)?;
    if reply.status == 404 {
        let unsupported = Cached::Realm(instance.to_owned(), false);
        throttle.insert(i64::MIN..i64::MAX, unsupported);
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
    let blocked = realm.account_type.as_deref() == Some("Federated");
    if (200..300).contains(&reply.status) {
        let now = clock.now_unix_seconds();
        let valid = now..now.saturating_add(86_400);
        throttle.insert(valid, Cached::Realm(request.url, blocked));
    }
    (!blocked).then_some(()).ok_or(federated)
}

pub fn request_token(
    transport: &dyn Transport,
    clock: &dyn Clock,
    authority: &Authority,
    input: &UsernamePasswordInput,
    throttle: &mut Throttle,
) -> Result<PasswordToken, UsernamePasswordError> {
    let decorated = scope::decorate(input.scope.as_deref().unwrap_or(DEFAULT_SCOPE))?;
    let now = clock.now_unix_seconds();
    let user = &input.username;
    let endpoint = &authority.token_endpoint;
    let key = [endpoint, &input.client_id, user, &decorated];
    let password = input.password.expose_secret().as_bytes();
    if let Some(reply) = throttle.lookup(now, key, password) {
        return reply.decode(&input.client_id, now);
    }
    reject_federated(transport, &authority.instance, user, throttle, clock)?;
    let request = HttpRequest {
        method: HttpMethod::Post,
        url: authority.token_endpoint.clone(),
        query: Vec::new(),
        headers: vec![("Accept".to_owned(), "application/json".to_owned())],
        form: password_form(input, &decorated),
    };
    let reply = transport.send_grant(&request, clock)?;
    let received = clock.now_unix_seconds();
    let result = reply.decode(&input.client_id, received);
    let ttl = reply.throttle_seconds()?;
    let failure = result.as_ref().err();
    if ttl > 0 && !failure.is_some_and(UsernamePasswordError::content_failure) {
        let valid = received..received.saturating_add(ttl);
        let shared = failure.is_some() && (reply.status != 400 || reply.retry_after.is_some());
        let secret = (!shared).then(|| input.password.clone());
        throttle.insert(valid, Cached::Grant(key.map(Clone::clone), secret, reply));
    }
    result
}
