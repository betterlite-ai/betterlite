use std::sync::Arc;

use async_trait::async_trait;
use betterlite_auth::auth_errors::conversion::{
    AuthFailure, as_proxy_exception, other_message_exception,
};
use betterlite_auth::auth_identity::records::{CredentialRef, Principal};
use betterlite_auth::auth_identity::roles::AuthMethod;
use betterlite_auth::auth_model_budgets::end_user::EndUserParams;
use betterlite_auth::identity_store::IdentityStore;
use betterlite_auth::identity_store::principal::{Projection, principal_from_key};
use betterlite_auth::master_database_auth::master_database_auth;
use betterlite_auth::master_database_auth::ports::{
    ConfiguredMaster, MasterDatabaseDependencies, MasterKeyCacheSink, MasterKeyResolver,
    PresentedCredential,
};
use betterlite_auth::master_database_auth::{MasterDatabaseRequest, MasterOutcome};
use betterlite_auth::master_key_admin::master_key_admin_auth;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_db::key_user_writes::hash::{hash_token, hash_token_if_needed};
use betterlite_error::proxy_enums::special_proxy_strings::{
    LITELLM_PROXY_ADMIN_NAME, LITELLM_PROXY_MASTER_KEY_ALIAS,
};
use betterlite_models::model_registration::JsonObject;
use chrono::Utc;
use secrecy::{ExposeSecret as _, SecretString};

use super::auth_identity::{AuthContext, StageFailure};
use super::auth_key_validation::{self, adapters::Ports};
use crate::state::ServerState;

mod tests;

// The lookup stage runs master_and_database once the proxy owns the identity store or the key cache; with neither
// installed the older key lookup keeps answering, so a bare boot behaves as it did before B2326.
pub(crate) async fn prefetch(
    state: &Arc<ServerState>,
    presented: Option<&SecretString>,
    master_key: &SecretString,
    route: &str,
) -> Result<Option<AuthContext>, StageFailure> {
    let resolver = resolver_for(state);
    if resolver.is_none() && state.master_database_auth.cache().is_none() {
        return Ok(None);
    }
    let is_master = is_master_credential(presented, master_key)?;
    if !is_master && resolver.is_none() {
        return Ok(None);
    }
    let request = StageRequest {
        presented,
        master_key,
        route,
        is_master,
    };
    let outcome = run(state, resolver, request).await?;
    Ok(Some(project(outcome.token, presented, is_master)))
}

// The credential facts the stage request carries; is_master_key_valid was compared just before it.
struct StageRequest<'request> {
    presented: Option<&'request SecretString>,
    master_key: &'request SecretString,
    route: &'request str,
    is_master: bool,
}

async fn run(
    state: &Arc<ServerState>,
    resolver: Option<Arc<dyn MasterKeyResolver>>,
    request: StageRequest<'_>,
) -> Result<MasterOutcome, StageFailure> {
    let slot = &state.master_database_auth;
    let cache = slot.cache();
    let missing_resolver = MissingResolver;
    let missing_cache = MissingCache;
    let resolver_ref: &dyn MasterKeyResolver = match resolver.as_deref() {
        Some(found) => found,
        None => &missing_resolver,
    };
    let cache_ref: &dyn MasterKeyCacheSink = match cache.as_deref() {
        Some(found) => found,
        None => &missing_cache,
    };
    let ports = Ports::new();
    let users = state.auth_key_validation.user_lookup(state, None);
    let validation =
        auth_key_validation::dependencies(&state.auth_key_validation, &ports, users.as_deref());
    let configured_master = ConfiguredMaster::Text(request.master_key.clone());
    let dependencies = MasterDatabaseDependencies {
        master_key: &configured_master,
        enable_jwt_auth: slot.enable_jwt_auth,
        resolver: resolver_ref,
        cache: cache_ref,
        validation: &validation,
    };
    let stage_request = MasterDatabaseRequest {
        presented: presented_credential(request.presented),
        is_master_key_valid: request.is_master,
        resolved_token: None,
        request_data: JsonObject::new(),
        route: request.route.to_owned(),
        start_time: Utc::now().fixed_offset(),
        parent_otel_span: None,
        end_user_params: EndUserParams::default(),
        end_user_object: None,
    };
    master_database_auth(&dependencies, stage_request)
        .await
        .map_err(stage_failure)
}

fn is_master_credential(
    presented: Option<&SecretString>,
    master_key: &SecretString,
) -> Result<bool, StageFailure> {
    let Some(presented) = presented else {
        return Ok(false);
    };
    let digest = hash_token(presented.expose_secret());
    let found = master_key_admin_auth(&digest, Some(master_key), LITELLM_PROXY_ADMIN_NAME)
        .map_err(|error| key_failure(&error.to_string()))?;
    Ok(found.is_some())
}

// The master branch is LiteLLM's master record; a virtual key projects exactly as the older lookup projected it.
fn project(
    token: UserAPIKeyAuth,
    presented: Option<&SecretString>,
    is_master: bool,
) -> AuthContext {
    let hashed = presented.map(|key| hash_token_if_needed(key.expose_secret()));
    let identifier = if is_master {
        LITELLM_PROXY_MASTER_KEY_ALIAS.to_owned()
    } else {
        hashed.unwrap_or_default()
    };
    let projection = Projection {
        auth_method: AuthMethod::ApiKey,
        issuer: None,
        subject_fallback: Some(&identifier),
        scopes: &[],
        credential_ref: Some(CredentialRef {
            key_id: None,
            token_id: Some(identifier.clone()),
        }),
        network: None,
    };
    let principal = principal_from_key(&token, projection);
    if is_master {
        return AuthContext {
            principal: Principal {
                subject: "master_key".to_owned(),
                ..principal
            },
        };
    }
    AuthContext { principal }
}

fn presented_credential(presented: Option<&SecretString>) -> PresentedCredential {
    match presented {
        Some(key) => PresentedCredential::Text(key.clone()),
        None => PresentedCredential::Missing,
    }
}

// B870's store resolves the key and hands back its own record; its failure translation is B757's.
fn resolver_for(state: &Arc<ServerState>) -> Option<Arc<dyn MasterKeyResolver>> {
    if let Some(resolver) = state.master_database_auth.resolver() {
        return Some(resolver);
    }
    let store = state.identity_store.store()?;
    Some(Arc::new(IdentityResolver { store }))
}

struct IdentityResolver {
    store: IdentityStore,
}

#[async_trait]
impl MasterKeyResolver for IdentityResolver {
    async fn resolve(&self, hashed_token: &str) -> Result<UserAPIKeyAuth, AuthFailure> {
        let principal = self
            .store
            .resolve(hashed_token)
            .await
            .map_err(|error| error.failure())?;
        IdentityStore::key_from_principal(&principal).map_err(|error| error.failure())
    }
}

// The master branch never calls the resolver, so this reports the absent database only if a composition asks for a key without one.
struct MissingResolver;

#[async_trait]
impl MasterKeyResolver for MissingResolver {
    async fn resolve(&self, _hashed_token: &str) -> Result<UserAPIKeyAuth, AuthFailure> {
        Err(AuthFailure::Other {
            message: "No connected db.".to_owned(),
            param: None,
        })
    }
}

// B734 installs the cache sink; until then the scheduled copy is dropped.
struct MissingCache;

impl MasterKeyCacheSink for MissingCache {
    fn schedule(&self, _hashed_token: String, _token: &UserAPIKeyAuth) {}
}

fn stage_failure(failure: AuthFailure) -> StageFailure {
    StageFailure::KeyLookup(Box::new(as_proxy_exception(&failure).exception().clone()))
}

fn key_failure(message: &str) -> StageFailure {
    StageFailure::KeyLookup(Box::new(other_message_exception(message)))
}
