use std::io;

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD_INDIFFERENT;
use indexmap::IndexMap;
use rust_decimal::Decimal;
use secrecy::SecretString;
use serde::de::{Error as _, IgnoredAny};
use serde_json::{Error as JsonError, Number};
use serde_with::{OneOrMany, serde_as};
use thiserror::Error;

use crate::azure_client_secret::ClientSecretError;
use record::RecordError;
use token::{IdentityClaims, PasswordTokenError as TokenError};

pub mod authority;
pub mod provider;
pub mod record;
pub mod scope;
pub mod token;
pub mod transport;

mod tests;

pub const DEFAULT_SCOPE: &str = "https://cognitiveservices.azure.com/.default";
pub const DEFAULT_AUTHORITY_HOST: &str = "login.microsoftonline.com";

#[derive(Debug, Clone, serde::Deserialize)]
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
    #[error(transparent)]
    Token(#[from] token::PasswordTokenError),
    #[error("{}{source}", if matches!(source, TokenError::RejectedReply { .. }) {
        format!("Authentication failed: HTTP {status}: ")
    } else if matches!(source, TokenError::Record(_) | TokenError::Shared(_)) {
        String::new()
    } else {
        "Authentication failed: ".to_owned()
    })]
    Authentication {
        status: u16,
        // Azure Identity attaches the HTTP response only when it can match the OAuth error.
        sdk_status: Option<u16>,
        source: TokenError,
    },
    #[error("Authentication failed: {source}")]
    Transport {
        #[from]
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

#[serde_as]
#[derive(serde::Deserialize)]
struct RawIdentity {
    #[serde_as(as = "OneOrMany<_>")]
    aud: Vec<String>,
    #[serde(flatten)]
    claims: IdentityClaims,
    nbf: Option<Number>,
    exp: Option<Number>,
}

fn decode_identity(raw: &str, client_id: &str, now: i64) -> Result<IdentityClaims, TokenError> {
    const SKEW: i64 = 120;
    // MSAL relies on the direct TLS exchange with the token endpoint and decodes only the payload.
    let payload = raw.split('.').nth(1).ok_or(TokenError::MissingPayload)?;
    let decoded = URL_SAFE_NO_PAD_INDIFFERENT.decode(payload)?;
    let mut id: RawIdentity = serde_json::from_slice(&decoded)?;
    let timestamp = |number: &Number| number.as_str().parse::<Decimal>();
    if let Some(start) = id.nbf
        && timestamp(&start)? > Decimal::from(now.saturating_add(SKEW))
    {
        tracing::warn!("Azure ID token is not yet valid");
    }
    let matched = id
        .aud
        .into_iter()
        .find(|value| client_id.is_empty() || value == client_id)
        .ok_or(TokenError::Audience)?;
    id.claims.aud = Some(matched);
    let exp = id.exp.ok_or_else(|| JsonError::missing_field("exp"))?;
    if timestamp(&exp)? < Decimal::from(now.saturating_sub(SKEW)) {
        tracing::warn!("Azure ID token has expired");
    }
    Ok(id.claims)
}

fn check_account(client_info: Option<&str>, subject: bool) -> Result<(), RecordError> {
    if let Some(raw) = client_info {
        let bytes = URL_SAFE_NO_PAD_INDIFFERENT.decode(raw)?;
        let info: IndexMap<String, IgnoredAny> = serde_json::from_slice(&bytes)?;
        if info.contains_key("uid") && info.contains_key("utid") {
            return Ok(());
        }
    }
    subject
        .then_some(())
        .ok_or(RecordError::ClaimMissing { claim: "sub" })
}
