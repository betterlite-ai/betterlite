use secrecy::ExposeSecret as _;
use subtle::ConstantTimeEq as _;

use super::proof::credential_binding_matches;
use super::{
    ActiveUserEmail, MCPOAuthIdentityBinding, RefreshCheck, RefreshOwnership, Rejection,
    UserCredentialStore, VerifiedRefreshToken,
};

mod tests;

pub(crate) const NO_USER_MESSAGE: &str =
    "the request carries no resolvable LiteLLM user identity to bind the credential to";
const NO_OWNERSHIP_MESSAGE: &str =
    "refresh_token grant without an id_token carries no refresh token to prove ownership of";
const PROVEN_MESSAGE: &str = "an identity envelope alone does not prove upstream principal binding";
const NOT_STORED_MESSAGE: &str =
    "the presented refresh_token is not the caller's stored credential for this server";

// LiteLLM's _evaluate_refresh_ownership: a grant without an id_token proves itself through the stored credential.
pub async fn evaluate_refresh_ownership<U, S>(
    store: &S,
    users: &U,
    check: &RefreshCheck<'_>,
) -> Result<String, Rejection>
where
    U: ActiveUserEmail,
    S: UserCredentialStore,
{
    match check.ownership {
        Some(RefreshOwnership::Proven) => Err(Rejection::binding_failed(PROVEN_MESSAGE.to_owned())),
        None => Err(Rejection::binding_failed(NO_OWNERSHIP_MESSAGE.to_owned())),
        Some(RefreshOwnership::Presented(presented)) => {
            let Some(user_id) = check.user_id.filter(|user_id| !user_id.is_empty()) else {
                return Err(Rejection::binding_failed(NO_USER_MESSAGE.to_owned()));
            };
            let Some(stored) =
                load_stored_refresh_token(store, users, check.binding, user_id, check.server_id)
                    .await
            else {
                return Err(Rejection::binding_failed(NOT_STORED_MESSAGE.to_owned()));
            };
            let same = bool::from(
                stored
                    .refresh_token
                    .expose_secret()
                    .as_bytes()
                    .ct_eq(presented.expose_secret().as_bytes()),
            );
            if !same {
                return Err(Rejection::binding_failed(NOT_STORED_MESSAGE.to_owned()));
            }
            Ok(stored.binding_proof)
        }
    }
}

// LiteLLM's _load_stored_refresh_token: the stored credential only counts while its proof still matches, and every failure reads as none.
pub async fn load_stored_refresh_token<U, S>(
    store: &S,
    users: &U,
    binding: &MCPOAuthIdentityBinding,
    user_id: &str,
    server_id: &str,
) -> Option<VerifiedRefreshToken>
where
    U: ActiveUserEmail,
    S: UserCredentialStore,
{
    let Ok(Some(credential)) = store.oauth_credential(user_id, server_id).await else {
        return None;
    };
    let matches = credential_binding_matches(
        users,
        binding,
        user_id,
        server_id,
        credential.identity_binding_proof.as_deref(),
    )
    .await;
    if !matches {
        return None;
    }
    let refresh_token = credential
        .refresh_token
        .filter(|token| !token.expose_secret().is_empty())?;
    let binding_proof = credential
        .identity_binding_proof
        .filter(|proof| !proof.is_empty())?;
    Some(VerifiedRefreshToken {
        refresh_token,
        binding_proof,
    })
}
