use std::io;
use std::slice;

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD_INDIFFERENT;
use rust_decimal::{Decimal, Error as DecimalError};
use secrecy::SecretString;
use serde::Deserialize;
use serde_json::Number;
use thiserror::Error;

use crate::azure_client_secret::ClientSecretError;
use token::{IdentityClaims, PasswordTokenError};

pub mod authority;
pub mod provider;
pub mod record;
pub mod scope;
pub mod token;
pub mod transport;

mod tests;

pub const DEFAULT_SCOPE: &str = "https://cognitiveservices.azure.com/.default";
pub const DEFAULT_AUTHORITY_HOST: &str = "login.microsoftonline.com";

#[derive(Debug, Clone, Deserialize)]
pub struct UsernamePasswordInput {
    pub client_id: String,
    pub username: String,
    pub password: SecretString,
    #[serde(default)]
    pub scope: Option<String>,
}

#[derive(Debug, Error)]
pub enum UsernamePasswordError {
    #[error(transparent)]
    Authority(#[from] ClientSecretError),
    // The provider distinguishes unusable HTTP 200 tokens from failed requests.
    #[error(transparent)]
    Token(PasswordTokenError),
    #[error("{}{source}", if matches!(source, PasswordTokenError::Record(_) | PasswordTokenError::Shared(_)) { "" } else { "Authentication failed: " })]
    Authentication {
        status: u16,
        // Azure Identity attaches the HTTP response only when it can match the OAuth error.
        sdk_status: Option<u16>,
        #[source]
        source: PasswordTokenError,
    },
    #[error("Authentication failed: {source}")]
    Transport {
        #[source]
        source: io::Error,
    },
    #[error("Authentication failed: You cannot use any scope value that is reserved.")]
    ReservedScope,
    #[error(
        "Authentication failed: the account is federated, and the WS-Trust sign-in it needs is not supported"
    )]
    FederatedAccount,
    #[error("the user realm response is not the expected JSON")]
    Realm(#[source] serde_json::Error),
    #[error("the token lifetime overflows the clock")]
    ExpiryOverflow,
    #[error("the token provider cache is poisoned")]
    ProviderCachePoisoned,
}

impl UsernamePasswordError {
    #[must_use]
    pub fn wire_status(&self) -> Option<u16> {
        if let Self::Authentication { status, .. } = self {
            return Some(*status);
        }
        matches!(self, Self::Token(_)).then_some(200)
    }
}

#[derive(Deserialize)]
#[serde(try_from = "Number")]
struct Timestamp(Decimal);

impl TryFrom<Number> for Timestamp {
    type Error = DecimalError;

    fn try_from(value: Number) -> Result<Self, Self::Error> {
        value.as_str().parse().map(Self)
    }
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
    exp: Timestamp,
    nbf: Option<Timestamp>,
}

fn decode_identity(
    raw: &str,
    client_id: &str,
    now: i64,
) -> Result<IdentityClaims, PasswordTokenError> {
    const SKEW: i64 = 120;
    // MSAL relies on the direct TLS exchange with the token endpoint and decodes only the payload.
    let payload = raw
        .split('.')
        .nth(1)
        .ok_or(PasswordTokenError::MissingPayload)?;
    let decoded = URL_SAFE_NO_PAD_INDIFFERENT.decode(payload)?;
    let mut identity: RawIdentity =
        serde_json::from_slice(&decoded).map_err(PasswordTokenError::Shape)?;
    if identity
        .nbf
        .is_some_and(|start| start.0 > Decimal::from(now.saturating_add(SKEW)))
    {
        tracing::warn!("Azure ID token is not yet valid");
    }
    let audiences = match &identity.aud {
        Audience::One(value) => slice::from_ref(value),
        Audience::Many(values) => values.as_slice(),
    };
    let matched = audiences
        .iter()
        .find(|value| client_id.is_empty() || value.as_str() == client_id)
        .ok_or(PasswordTokenError::Audience)?;
    identity.claims.aud = Some(matched.clone());
    if identity.exp.0 < Decimal::from(now.saturating_sub(SKEW)) {
        tracing::warn!("Azure ID token has expired");
    }
    Ok(identity.claims)
}
