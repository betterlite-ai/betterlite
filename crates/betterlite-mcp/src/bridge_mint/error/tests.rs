#![cfg(test)]
use super::{BridgeMintError, mint_error_from_failure, refresh_error_from_failure};
use crate::gateway_dcr::oauth_error::{OauthErrorCode, OauthErrorResponse as _};
use crate::gateway_dcr::ports::ReloadUserFailure;
use rstest::rstest;

#[rstest]
#[case::no_identity(
    BridgeMintError::NoIdentity,
    400,
    OauthErrorCode::InvalidRequest,
    "this server issues a gateway-bound credential; complete the interactive sign-in, or send a litellm credential (x-litellm-api-key or Authorization) on the token request"
)]
#[case::jwt_client_policy_unsupported(
    BridgeMintError::JwtClientPolicyUnsupported,
    400,
    OauthErrorCode::InvalidRequest,
    "JWT bridge minting is not supported with a claim-based MCP client allowlist; the bridge credential cannot preserve the signed client identity"
)]
#[case::invalid_refresh(
    BridgeMintError::InvalidRefresh,
    400,
    OauthErrorCode::InvalidGrant,
    "the refresh credential is not a valid, live refresh envelope for this server; re-run authorization_code to obtain a new one"
)]
#[case::identity_unavailable(
    BridgeMintError::IdentityUnavailable,
    503,
    OauthErrorCode::TemporarilyUnavailable,
    "the authentication database is temporarily unreachable; retry shortly"
)]
#[case::identity_faulted(
    BridgeMintError::IdentityFaulted,
    503,
    OauthErrorCode::TemporarilyUnavailable,
    "the authentication database reported a fault that is not a transient outage; retrying will not help until the gateway deployment is repaired"
)]
#[case::identity_unresolvable(
    BridgeMintError::IdentityUnresolvable,
    500,
    OauthErrorCode::ServerError,
    "the gateway could not resolve the litellm identity for this request"
)]
#[case::not_configured(
    BridgeMintError::NotConfigured,
    500,
    OauthErrorCode::ServerError,
    "the gateway is not configured to mint a gateway-bound credential (master_key is not set)"
)]
#[case::no_upstream_token(
    BridgeMintError::NoUpstreamToken,
    502,
    OauthErrorCode::ServerError,
    "the upstream token response has no usable access_token"
)]
#[case::upstream_token_expired(
    BridgeMintError::UpstreamTokenExpired,
    502,
    OauthErrorCode::ServerError,
    "the upstream token response reports an already-expired lifetime"
)]
#[case::upstream_lifetime_unrepresentable(
    BridgeMintError::UpstreamLifetimeUnrepresentable,
    502,
    OauthErrorCode::ServerError,
    "the upstream token response reports an unrepresentable lifetime"
)]
#[case::too_large(
    BridgeMintError::TooLarge,
    502,
    OauthErrorCode::ServerError,
    "the upstream token is too large to seal into a gateway-bound credential"
)]
fn statuses(
    #[case] error: BridgeMintError,
    #[case] status: u16,
    #[case] code: OauthErrorCode,
    #[case] description: &str,
) {
    let oauth = error.to_oauth_error();
    assert_eq!(oauth.status, status);
    assert_eq!(oauth.error, code);
    assert_eq!(oauth.description, description);
    assert_eq!(
        oauth.headers(),
        [("Cache-Control", "no-store"), ("Pragma", "no-cache")]
    );
}
#[rstest]
#[case::missing(
    ReloadUserFailure::NoActiveKey,
    BridgeMintError::NoIdentity,
    BridgeMintError::InvalidRefresh
)]
#[case::unavailable(
    ReloadUserFailure::Unavailable,
    BridgeMintError::IdentityUnavailable,
    BridgeMintError::IdentityUnavailable
)]
#[case::fault(
    ReloadUserFailure::Faulted,
    BridgeMintError::IdentityFaulted,
    BridgeMintError::IdentityFaulted
)]
#[case::unresolvable(
    ReloadUserFailure::Unresolvable,
    BridgeMintError::IdentityUnresolvable,
    BridgeMintError::IdentityUnresolvable
)]
fn failures(
    #[case] failure: ReloadUserFailure,
    #[case] mint: BridgeMintError,
    #[case] refresh: BridgeMintError,
) {
    assert_eq!(mint_error_from_failure(failure), mint);
    assert_eq!(refresh_error_from_failure(failure), refresh);
}
