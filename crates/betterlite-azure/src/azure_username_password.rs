use std::io;
use std::ops::Range;
use std::sync::Arc;

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD_INDIFFERENT;
use indexmap::IndexMap;
use rust_decimal::Decimal;
use secrecy::{ExposeSecret as _, SecretString};
use serde::de::{Error as _, IgnoredAny};
use serde_json::{Error as JsonError, Number};
use serde_with::{OneOrMany, serde_as};
use subtle::ConstantTimeEq as _;
use thiserror::Error;

use crate::azure_client_secret::ClientSecretError;
use crate::azure_hosted_identity::decode::ReplyScalar;
use record::RecordError;
use token::{IdentityClaims, PasswordTokenError as TokenError};
use transport::{GrantReply, ReplyError};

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
    #[error("{1}")]
    Token(u16, #[source] TokenError),
    #[error("Authentication failed: {}{source}", if matches!(source, TokenError::RejectedReply { .. }) { format!("HTTP {status}: ") } else { String::new() })]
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
    const fn rejected(status: u16, media_type: Option<String>, source: ReplyError) -> Self {
        Self::Authentication {
            status,
            sdk_status: None,
            source: TokenError::RejectedReply { media_type, source },
        }
    }

    const fn content_failure(&self) -> bool {
        matches!(self, Self::Authentication {
            source: TokenError::RejectedReply { source, .. }, ..
        } if !matches!(source, ReplyError::NonJson))
    }

    #[must_use]
    pub const fn wire_status(&self) -> Option<u16> {
        if let Self::Authentication { status, .. } | Self::Token(status, _) = self {
            Some(*status)
        } else {
            None
        }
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
    let mut audiences = id.aud.into_iter();
    let matched = audiences.find(|value| client_id.is_empty() || value == client_id);
    id.claims.aud = Some(matched.ok_or(TokenError::Audience)?);
    let exp = id.exp.ok_or_else(|| JsonError::missing_field("exp"))?;
    if timestamp(&exp)? < Decimal::from(now.saturating_sub(SKEW)) {
        tracing::warn!("Azure ID token has expired");
    }
    Ok(id.claims)
}

type ClaimKeys = IndexMap<String, IgnoredAny>;

fn check_account(client_info: Option<&str>, subject: bool) -> Result<(), RecordError> {
    if let Some(raw) = client_info {
        let bytes = URL_SAFE_NO_PAD_INDIFFERENT.decode(raw)?;
        let info: ClaimKeys = serde_json::from_slice(&bytes)?;
        if info.contains_key("uid") && info.contains_key("utid") {
            return Ok(());
        }
    }
    let missing = RecordError::ClaimMissing { claim: "sub" };
    subject.then_some(()).ok_or(missing)
}

fn check_expiry(field: &'static str, value: Option<&ReplyScalar>) -> Result<(), TokenError> {
    match value {
        Some(ReplyScalar::Text(text)) => {
            text.parse::<i64>()
                .map_err(|source| TokenError::InvalidExpiry(text.clone(), source))?;
            Ok(())
        }
        Some(ReplyScalar::Bool(_) | ReplyScalar::Nested(_)) => {
            // The shared decoder reports expires_in type errors after building the record.
            if field == "expires_in" {
                return Ok(());
            }
            Err(TokenError::FieldType { field })
        }
        Some(ReplyScalar::Number(_)) | None => Ok(()),
    }
}

#[derive(serde::Deserialize)]
struct RealmEnvelope {
    account_type: Option<String>,
}

fn check_realm(body: &SecretString) -> Result<(), UsernamePasswordError> {
    let realm: RealmEnvelope =
        serde_json::from_str(body.expose_secret()).map_err(UsernamePasswordError::Realm)?;
    if realm.account_type.as_deref() == Some("Federated") {
        return Err(UsernamePasswordError::FederatedAccount);
    }
    Ok(())
}

enum Cached {
    Grant([String; 4], Option<SecretString>, GrantReply),
    Realm(String, Option<Arc<SecretString>>),
}

#[derive(Default)]
pub struct Throttle(Vec<(Range<i64>, Cached)>);

impl Throttle {
    fn realm(&self, instance: &str, url: &str) -> Option<Result<(), UsernamePasswordError>> {
        for (_, entry) in &self.0 {
            if let Cached::Realm(key, body) = entry
                && (key == instance || key == url)
            {
                return Some(body.as_deref().map_or(Ok(()), check_realm));
            }
        }
        None
    }

    fn insert(&mut self, valid: Range<i64>, reply: Cached) {
        let index = self.0.partition_point(|entry| entry.0.end > valid.end);
        self.0.insert(index, (valid, reply));
        self.0.truncate(1024);
    }

    fn lookup(&mut self, now: i64, key: [&String; 4], password: &[u8]) -> Option<&GrantReply> {
        self.0.retain(|entry| entry.0.contains(&now));
        for (_, entry) in &self.0 {
            if let Cached::Grant(previous, secret, reply) = entry
                && previous.each_ref() == key
                && secret.as_ref().is_none_or(|value| {
                    bool::from(password.ct_eq(value.expose_secret().as_bytes()))
                })
            {
                return Some(reply);
            }
        }
        None
    }
}
