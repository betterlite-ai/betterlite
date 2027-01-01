use std::sync::Arc;

use async_trait::async_trait;
use betterlite_auth::auth_identity::errors::AuthError;
use betterlite_auth::auth_key_lookup::error::KeyLookupError;
use betterlite_auth::identity_store::IdentityStore;
use betterlite_auth::identity_store::error::IdentityStoreError;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_server_mcp::lens_billing::key_validation::{KeyResolver, LensKey};
use serde::Deserialize;

use crate::state::ServerState;
use crate::state::auth_key_lookup::Slot as AuthKeyLookupSlot;

// validate_key's IdentityStore(prisma_client, user_api_key_cache).resolve over the store B052's key auth installs
pub struct StoreKeys {
    pub server: Arc<ServerState>,
}

// the UserAPIKeyAuth fields validate_key reads, taken from the key's serde form
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct KeyFlags {
    blocked: Option<bool>,
    is_session_token: bool,
    team_id: Option<String>,
}

pub(crate) fn store_error(hashed_token: &str, error: &IdentityStoreError) -> AuthError {
    match error {
        IdentityStoreError::KeyLookup(KeyLookupError::MissingKey { .. }) => {
            AuthError::KeyNotFound {
                hashed_token: hashed_token.to_owned(),
            }
        }
        IdentityStoreError::KeyLookup(KeyLookupError::NotInCache { .. }) => {
            AuthError::KeyNotInCache {
                hashed_token: hashed_token.to_owned(),
            }
        }
        IdentityStoreError::KeyLookup(KeyLookupError::NoDatabase) => {
            AuthError::NoDatabaseConnection
        }
        IdentityStoreError::PrincipalMissingSourceKey => AuthError::PrincipalMissingSourceKey,
        IdentityStoreError::KeyLookup(
            KeyLookupError::Read(_)
            | KeyLookupError::Lookup(_)
            | KeyLookupError::Row(_)
            | KeyLookupError::NotAnObject
            | KeyLookupError::Json(_)
            | KeyLookupError::Permission(_)
            | KeyLookupError::CacheWrite(_),
        )
        | IdentityStoreError::Cache(_)
        | IdentityStoreError::MissingPorts { .. } => {
            // the Lens error has no variant for a failed read, and LiteLLM answers one with a 500 as this one maps
            tracing::error!(%error, "the Lens analysis key could not be resolved");
            AuthError::NoDatabaseConnection
        }
    }
}

#[async_trait]
impl KeyResolver for StoreKeys {
    async fn resolve(&self, hashed_token: &str) -> Result<LensKey, AuthError> {
        let _installed = AuthKeyLookupSlot::install(&self.server).await;
        let Some(store) = self.server.identity_store.store() else {
            return Err(AuthError::NoDatabaseConnection);
        };
        let principal = store
            .resolve(hashed_token)
            .await
            .map_err(|error| store_error(hashed_token, &error))?;
        let key = IdentityStore::key_from_principal(&principal)
            .map_err(|error| store_error(hashed_token, &error))?;
        lens_key(&key)
    }
}

// key.blocked, key.is_session_token and key.team_id as validate_key reads them
pub(crate) fn lens_key(key: &UserAPIKeyAuth) -> Result<LensKey, AuthError> {
    let flags: KeyFlags = serde_json::to_string(key)
        .and_then(|text| serde_json::from_str(&text))
        .map_err(|error| {
            tracing::error!(%error, "the resolved Lens analysis key has unreadable fields");
            AuthError::PrincipalMissingSourceKey
        })?;
    Ok(LensKey {
        blocked: flags.blocked == Some(true),
        is_session_token: flags.is_session_token,
        team_id: flags.team_id,
    })
}
