use super::grant::UpstreamGrantRejection;
use crate::gateway_dcr::oauth_error::{OauthError, OauthErrorCode};
use crate::gateway_dcr::ports::ReloadUserFailure;
use serde::{Deserialize, Serialize};
use thiserror::Error;
mod tests;

#[derive(Clone, Copy, Debug, Deserialize, Eq, Error, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum BridgeMintError {
    #[error("no_identity")]
    NoIdentity,
    #[error("jwt_client_policy_unsupported")]
    JwtClientPolicyUnsupported,
    #[error("invalid_refresh")]
    InvalidRefresh,
    #[error("identity_unavailable")]
    IdentityUnavailable,
    #[error("identity_faulted")]
    IdentityFaulted,
    #[error("identity_unresolvable")]
    IdentityUnresolvable,
    #[error("not_configured")]
    NotConfigured,
    #[error("no_upstream_token")]
    NoUpstreamToken,
    #[error("upstream_token_expired")]
    UpstreamTokenExpired,
    #[error("upstream_lifetime_unrepresentable")]
    // ast-grep-ignore: no-long-names - B4666 requires this public name
    UpstreamLifetimeUnrepresentable,
    #[error("too_large")]
    TooLarge,
}
impl BridgeMintError {
    #[must_use]
    pub fn to_oauth_error(self) -> OauthError {
        let (status, error) = match self {
            Self::NoIdentity | Self::JwtClientPolicyUnsupported => {
                (400, OauthErrorCode::InvalidRequest)
            }
            Self::InvalidRefresh => (400, OauthErrorCode::InvalidGrant),
            Self::IdentityUnavailable | Self::IdentityFaulted => {
                (503, OauthErrorCode::TemporarilyUnavailable)
            }
            Self::IdentityUnresolvable | Self::NotConfigured => (500, OauthErrorCode::ServerError),
            Self::NoUpstreamToken
            | Self::UpstreamTokenExpired
            // ast-grep-ignore: no-long-names - B4666 requires this public name
            | Self::UpstreamLifetimeUnrepresentable
            | Self::TooLarge => (502, OauthErrorCode::ServerError),
        };
        OauthError {
            status,
            error,
            description: description(self).to_owned(),
        }
    }
}
const fn description(error: BridgeMintError) -> &'static str {
    match error {
        BridgeMintError::NoIdentity => {
            "this server issues a gateway-bound credential; complete the interactive sign-in, or send a litellm credential (x-litellm-api-key or Authorization) on the token request"
        }
        BridgeMintError::JwtClientPolicyUnsupported => {
            "JWT bridge minting is not supported with a claim-based MCP client allowlist; the bridge credential cannot preserve the signed client identity"
        }
        BridgeMintError::InvalidRefresh => {
            "the refresh credential is not a valid, live refresh envelope for this server; re-run authorization_code to obtain a new one"
        }
        BridgeMintError::IdentityUnavailable => {
            "the authentication database is temporarily unreachable; retry shortly"
        }
        BridgeMintError::IdentityFaulted => {
            "the authentication database reported a fault that is not a transient outage; retrying will not help until the gateway deployment is repaired"
        }
        BridgeMintError::IdentityUnresolvable => {
            "the gateway could not resolve the litellm identity for this request"
        }
        BridgeMintError::NotConfigured => {
            "the gateway is not configured to mint a gateway-bound credential (master_key is not set)"
        }
        BridgeMintError::NoUpstreamToken => {
            "the upstream token response has no usable access_token"
        }
        BridgeMintError::UpstreamTokenExpired => {
            "the upstream token response reports an already-expired lifetime"
        }
        // ast-grep-ignore: no-long-names - B4666 requires this public name
        BridgeMintError::UpstreamLifetimeUnrepresentable => {
            "the upstream token response reports an unrepresentable lifetime"
        }
        BridgeMintError::TooLarge => {
            "the upstream token is too large to seal into a gateway-bound credential"
        }
    }
}

#[must_use]
pub const fn mint_error_from_failure(failure: ReloadUserFailure) -> BridgeMintError {
    match failure {
        ReloadUserFailure::NoActiveKey => BridgeMintError::NoIdentity,
        ReloadUserFailure::Unavailable => BridgeMintError::IdentityUnavailable,
        ReloadUserFailure::Faulted => BridgeMintError::IdentityFaulted,
        ReloadUserFailure::Unresolvable => BridgeMintError::IdentityUnresolvable,
    }
}
#[must_use]
pub const fn refresh_error_from_failure(failure: ReloadUserFailure) -> BridgeMintError {
    match failure {
        ReloadUserFailure::NoActiveKey => BridgeMintError::InvalidRefresh,
        ReloadUserFailure::Unavailable => BridgeMintError::IdentityUnavailable,
        ReloadUserFailure::Faulted => BridgeMintError::IdentityFaulted,
        ReloadUserFailure::Unresolvable => BridgeMintError::IdentityUnresolvable,
    }
}
#[must_use]
pub const fn mint_error_from_rejection(rejection: UpstreamGrantRejection) -> BridgeMintError {
    match rejection {
        UpstreamGrantRejection::NoAccessToken => BridgeMintError::NoUpstreamToken,
        UpstreamGrantRejection::ExpiredLifetime => BridgeMintError::UpstreamTokenExpired,
    }
}
