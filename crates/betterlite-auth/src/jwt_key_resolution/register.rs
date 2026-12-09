use betterlite_db::key_user_writes::hash::hash_token;
use betterlite_paths::paths::Document;
use secrecy::ExposeSecret as _;

use crate::auth_errors::conversion::AuthFailure;
use crate::auth_key_lookup::jwt::get_jwt_key_mapping_object;
use crate::resolved_key::auth::UserAPIKeyAuth;

use super::lookup::{mapping_failure, resolve_jwt_to_virtual_key};
use super::pending::PendingAutoRegister;
use super::ports::{
    AutoRegisterDependencies, LookupDependencies, MappingWriteError, NewKey, NewMapping,
    RegistrationIdentity, Resolution,
};

// The caller's two steps: map the claim, then register it once auth_builder validated the identity.
pub async fn resolve_or_register(
    claims: &Document,
    lookup: &LookupDependencies<'_>,
    registration: &AutoRegisterDependencies<'_>,
    identity: &RegistrationIdentity,
) -> Result<Option<Box<UserAPIKeyAuth>>, Box<AuthFailure>> {
    match resolve_jwt_to_virtual_key(claims, lookup).await? {
        Resolution::Key(key) => Ok(Some(key)),
        Resolution::Fallback => Ok(None),
        Resolution::Pending(pending) => auto_register_jwt_mapping(&pending, identity, registration)
            .await
            .map(Some),
    }
}
const CREATOR: &str = "auto_register";
const RACE_LOST_STATUS: u16 = 503;
// _auto_register_jwt_mapping: persist the key, then its mapping, then cache the hash before resolving the new identity.
pub async fn auto_register_jwt_mapping(
    pending: &PendingAutoRegister,
    identity: &RegistrationIdentity,
    deps: &AutoRegisterDependencies<'_>,
) -> Result<Box<UserAPIKeyAuth>, Box<AuthFailure>> {
    let plaintext = deps
        .keys
        .create(NewKey {
            team_id: identity.team_id.as_deref(),
            user_id: identity.user_id.as_deref(),
            organization_id: identity.org_id.as_deref(),
            agent_id: identity.agent_id.as_deref(),
            metadata_claim_field: &pending.claim_field,
            metadata_claim_value: &pending.claim_value,
        })
        .await?;
    let token_hash = hash_token(plaintext.expose_secret());
    let mapping = NewMapping {
        jwt_issuer: pending.jwt_issuer.as_deref().unwrap_or(""),
        jwt_claim_name: &pending.claim_field,
        jwt_claim_value: &pending.claim_value,
        token: &token_hash,
        created_by: CREATOR,
        updated_by: CREATOR,
    };
    let winner_hash = match deps.mappings.create(mapping).await {
        Ok(()) => token_hash,
        Err(error) => {
            // LiteLLM reads str(e).lower() for "unique" or "p2002" to tell the race conflict apart
            let lowered = error.message.to_lowercase();
            if lowered.contains("unique") || lowered.contains("p2002") {
                race_winner(pending, &token_hash, deps).await?
            } else {
                return Err(mapping_write_failure(error));
            }
        }
    };
    finish(pending, identity, &winner_hash, deps).await
}
// A concurrent request won the unique constraint: delete this request's orphan, then continue with the winner.
async fn race_winner(
    pending: &PendingAutoRegister,
    orphan_hash: &str,
    deps: &AutoRegisterDependencies<'_>,
) -> Result<String, Box<AuthFailure>> {
    tracing::debug!(
        "JWT Key Mapping (auto_register): unique conflict on create: deleting orphaned virtual key and fetching winner's mapping for {}='{}'.",
        pending.claim_field,
        pending.claim_value
    );
    if let Err(error) = deps.mappings.delete_key(orphan_hash).await {
        // the orphan is unmapped and inert; failing the request to clean it would break the race contract
        tracing::warn!(
            "JWT Key Mapping (auto_register): failed to delete orphaned key after race: {error}"
        );
    }
    let Some(source) = deps.source else {
        return Err(race_lost());
    };
    let winner = get_jwt_key_mapping_object(
        &pending.claim_field,
        &pending.claim_value,
        pending.jwt_issuer.as_deref(),
        source,
    )
    .await
    .map_err(|cause| mapping_failure(&cause))?;
    winner.map_or_else(|| Err(race_lost()), Ok)
}
// The winner's mapping vanished before the re-fetch; answering with team auth would be less restrictive than configured.
fn race_lost() -> Box<AuthFailure> {
    Box::new(AuthFailure::Http {
        detail: "JWT Key Mapping: AUTO_REGISTER race resolution failed: winner's mapping was concurrently removed. Retry the request.".to_owned(),
        param: None,
        status_code: RACE_LOST_STATUS,
        invalid_virtual_key: false,
    })
}
// The hash is cached for the configured TTL, and only then is the new key resolved and stamped with the validated identity.
async fn finish(
    pending: &PendingAutoRegister,
    identity: &RegistrationIdentity,
    token_hash: &str,
    deps: &AutoRegisterDependencies<'_>,
) -> Result<Box<UserAPIKeyAuth>, Box<AuthFailure>> {
    deps.cache
        .set(
            &pending.cache_key,
            token_hash,
            deps.settings.virtual_keys.virtual_key_mapping_cache_ttl,
        )
        .await?;
    tracing::info!(
        "JWT Key Mapping (auto_register): created new virtual key for {}='{}'.",
        pending.claim_field,
        pending.claim_value
    );
    let mut key = deps.identity.resolve(token_hash).await?;
    key.view.token.org_id.clone_from(&identity.org_id);
    key.view.end_user_id.clone_from(&identity.end_user_id);
    key.extra.api_key.0.clone_from(&key.view.token.token);
    Ok(Box::new(key))
}
// A non-race failure leaves the key that was already persisted; a database failure keeps B757's 401/503 mapping.
fn mapping_write_failure(error: MappingWriteError) -> Box<AuthFailure> {
    let MappingWriteError { message, database } = error;
    Box::new(database.map_or(
        AuthFailure::Other {
            message,
            param: None,
        },
        |cause| AuthFailure::Database(*cause),
    ))
}
