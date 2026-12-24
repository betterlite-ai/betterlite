use betterlite_auth::auth_identity::records::{CredentialRef, Principal};
use betterlite_auth::auth_identity::roles::AuthMethod;
use betterlite_auth::auth_key_lookup::KeyLookupOutcome;
use betterlite_auth::identity_store::principal::{Projection, principal_from_key};
use betterlite_auth::master_key_admin::{MasterKeyAdminError, master_key_admin_auth};
use betterlite_error::proxy_enums::special_proxy_strings::{
    LITELLM_PROXY_ADMIN_NAME, LITELLM_PROXY_MASTER_KEY_ALIAS,
};
use betterlite_models::key_digest::hashing::hash_token;
use secrecy::{ExposeSecret as _, SecretString};

#[cfg(any(test, feature = "testing"))]
pub mod testing;

#[derive(Clone, Debug)]
pub struct AuthContext {
    pub principal: Principal,
}

// The master key authenticates as LiteLLM's master key record, projected the way _resolve_request_principal projects any key.
pub fn master_key_context(
    presented: Option<&SecretString>,
    master_key: &SecretString,
) -> Result<Option<AuthContext>, MasterKeyAdminError> {
    let Some(key) = presented else {
        return Ok(None);
    };
    let digest = hash_token(key.expose_secret());
    let Some(record) = master_key_admin_auth(&digest, Some(master_key), LITELLM_PROXY_ADMIN_NAME)?
    else {
        return Ok(None);
    };
    let projection = Projection {
        auth_method: AuthMethod::ApiKey,
        issuer: None,
        subject_fallback: Some(LITELLM_PROXY_MASTER_KEY_ALIAS),
        scopes: &[],
        credential_ref: Some(CredentialRef {
            key_id: None,
            token_id: Some(LITELLM_PROXY_MASTER_KEY_ALIAS.to_owned()),
        }),
        network: None,
    };
    let principal = Principal {
        subject: "master_key".to_owned(),
        ..principal_from_key(&record, projection)
    };
    Ok(Some(AuthContext { principal }))
}

// The fallback path projects the key exactly as IdentityStore::resolve_as does, so both paths agree.
#[must_use]
pub fn key_context(outcome: &KeyLookupOutcome) -> AuthContext {
    let projection = Projection {
        auth_method: AuthMethod::ApiKey,
        issuer: None,
        subject_fallback: Some(&outcome.hashed_token),
        scopes: &[],
        credential_ref: Some(CredentialRef {
            key_id: None,
            token_id: Some(outcome.hashed_token.clone()),
        }),
        network: None,
    };
    AuthContext {
        principal: principal_from_key(&outcome.auth, projection),
    }
}

mod tests;
