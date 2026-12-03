use super::error::{BridgeMintError, mint_error_from_rejection};
use super::grant::{TokenResponse, grant_from_token_response, upstream_refresh_credential};
use crate::envelope::{
    EnvelopeIdentity, EnvelopeKeys, EnvelopeMintError, mint_envelope, mint_refresh_envelope,
};
use betterlite_secrets::secret_codec::NonceSource;
use chrono::{DateTime, Utc};
use secrecy::{ExposeSecret as _, SecretString};
use serde::Serialize;
mod tests;

#[derive(Debug)]
pub struct BridgeMintReady {
    pub identity: EnvelopeIdentity,
    pub keys: EnvelopeKeys,
}
#[derive(Debug)]
pub struct BridgeRefreshReady {
    pub ready: BridgeMintReady,
    pub upstream_refresh_token: SecretString,
    pub upstream_scope: Option<String>,
}
#[derive(Debug)]
pub struct BridgeTokenBody {
    pub access_token: SecretString,
    pub expires_in: i64,
    pub refresh_token: Option<SecretString>,
}
#[derive(Serialize)]
pub struct TokenBody<'body> {
    access_token: &'body str,
    token_type: &'static str,
    expires_in: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    refresh_token: Option<&'body str>,
}
pub trait BridgeTokenResponse {
    fn body(&self) -> TokenBody<'_>;
}
impl BridgeTokenResponse for BridgeTokenBody {
    fn body(&self) -> TokenBody<'_> {
        TokenBody {
            access_token: self.access_token.expose_secret(),
            token_type: "Bearer",
            expires_in: self.expires_in,
            refresh_token: self
                .refresh_token
                .as_ref()
                .map(|token| token.expose_secret()),
        }
    }
}

pub fn finish_bridge_mint<N: NonceSource>(
    ready: &BridgeMintReady,
    server_id: &str,
    response: &TokenResponse,
    now: DateTime<Utc>,
    nonces: &N,
) -> Result<BridgeTokenBody, BridgeMintError> {
    let grant = grant_from_token_response(response).map_err(mint_error_from_rejection)?;
    let sealed = mint_envelope(ready.identity.clone(), grant, &ready.keys, now, nonces).map_err(
        |error| match error {
            EnvelopeMintError::EnvelopeUnrepresentable { .. } => {
                // ast-grep-ignore: no-long-names - B4666 requires this public name
                BridgeMintError::UpstreamLifetimeUnrepresentable
            }
            EnvelopeMintError::EnvelopeTooLarge { .. }
            | EnvelopeMintError::SigningKeyTooShort
            | EnvelopeMintError::EncryptionKeyEmpty
            | EnvelopeMintError::IdentityFieldEmpty
            | EnvelopeMintError::TokenEmpty
            | EnvelopeMintError::ExpiresInInvalid
            | EnvelopeMintError::Seal { .. }
            | EnvelopeMintError::Serialize { .. } => BridgeMintError::TooLarge,
        },
    )?;
    let rounded_now = now
        .timestamp()
        .saturating_add(i64::from(now.timestamp_subsec_nanos() > 0));
    Ok(BridgeTokenBody {
        access_token: sealed.token,
        expires_in: sealed
            .expires_at
            .timestamp()
            .saturating_sub(rounded_now)
            .max(0),
        refresh_token: seal_refresh_envelope(ready, server_id, response, now, nonces),
    })
}

#[must_use]
pub fn seal_refresh_envelope<N: NonceSource>(
    ready: &BridgeMintReady,
    server_id: &str,
    response: &TokenResponse,
    now: DateTime<Utc>,
    nonces: &N,
) -> Option<SecretString> {
    let refresh = upstream_refresh_credential(response)?;
    match mint_refresh_envelope(ready.identity.clone(), refresh, &ready.keys, now, nonces) {
        Ok(sealed) => Some(sealed.token),
        Err(_error) => {
            tracing::warn!(
                "bridge mint: the upstream refresh token is too large to seal into a refresh envelope for server={server_id}; issuing an access-only response, so the client re-authenticates at access expiry"
            );
            None
        }
    }
}
