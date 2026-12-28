use std::sync::Arc;

use async_trait::async_trait;
use betterlite_auth::auth_errors::conversion::{AuthFailure, other_message_exception};
use betterlite_auth::auth_identity::records::{CredentialRef, Principal};
use betterlite_auth::auth_identity::roles::AuthMethod;
use betterlite_auth::auth_key_validation::ports::{
    TeamLookup as ValidationTeamLookup, TeamSnapshot, TeamSource as ValidationTeamSource,
};
use betterlite_auth::auth_model_budgets::end_user::EndUserParams;
use betterlite_auth::auth_team_lookup::lookup::{TeamRequest, TeamSource as LookupSource};
use betterlite_auth::auth_team_lookup::team::get_team_object;
use betterlite_auth::identity_store::IdentityStore;
use betterlite_auth::identity_store::principal::{Projection, principal_from_key};
use betterlite_auth::master_database_auth::ports::{
    ConfiguredMaster, MasterDatabaseDependencies, MasterKeyCacheSink, MasterKeyResolver,
    PresentedCredential,
};
use betterlite_auth::master_database_auth::resolve_with_state;
use betterlite_auth::master_database_auth::{
    MasterDatabaseRequest, MasterOutcome, is_master_record,
};
use betterlite_auth::master_key_admin::master_key_admin_auth;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_db::identity_rows::Payload;
use betterlite_db::key_user_writes::hash::{hash_token, hash_token_if_needed};
use betterlite_error::proxy_enums::special_proxy_strings::{
    LITELLM_PROXY_ADMIN_NAME, LITELLM_PROXY_MASTER_KEY_ALIAS,
};
use betterlite_models::model_registration::JsonObject;
use chrono::Utc;
use secrecy::{ExposeSecret as _, SecretString};
use tokio_util::task::TaskTracker;

use super::auth_identity::{AuthContext, StageFailure};
use super::auth_key_validation::{self, adapters::Ports};
use crate::budget_services::reservation_ports::validation::ValidationSpend;
use crate::state::ServerState;
use crate::state::auth_key_lookup::Slot as AuthKeyLookupSlot;
use crate::state::shared::routed_stores;

mod tests;

// With neither collaborator installed, the existing key lookup continues to answer.
pub(crate) async fn prefetch(
    state: &Arc<ServerState>,
    presented: Option<&SecretString>,
    master_key: &SecretString,
    route: &str,
) -> Result<Option<AuthContext>, StageFailure> {
    let resolver = resolver_for(state).await;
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
    Ok(Some(project(&outcome.token, presented, is_master)))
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
    let stage_request = MasterDatabaseRequest {
        presented: request
            .presented
            .map_or(PresentedCredential::Missing, |key| {
                PresentedCredential::Text(key.clone())
            }),
        is_master_key_valid: request.is_master,
        resolved_token: None,
        request_data: JsonObject::new(),
        route: request.route.to_owned(),
        start_time: Utc::now().fixed_offset(),
        parent_otel_span: None,
        end_user_params: EndUserParams::default(),
        end_user_object: None,
    };
    resolve(state, resolver, stage_request, request.master_key).await
}
pub(crate) async fn resolve(
    state: &Arc<ServerState>,
    resolver: Option<Arc<dyn MasterKeyResolver>>,
    stage_request: MasterDatabaseRequest,
    master_key: &SecretString,
) -> Result<MasterOutcome, StageFailure> {
    let slot = &state.master_database_auth;
    let cache = slot.cache();
    let resolver_ref = resolver.as_deref().unwrap_or(&MissingResolver);
    let cache_ref = cache.as_deref().unwrap_or(&MissingCache);
    let ports = Ports::new();
    let teams = DatabaseTeams {
        state: Arc::clone(state),
        tasks: state.auth_key_lookup.tasks.clone(),
    };
    let users = state.auth_key_validation.user_lookup(state, None);
    let spend = ValidationSpend {
        budget: &state.shared.budget,
        fail_closed: state.current_spend.fail_closed_budget_enforcement,
    };
    let mut validation =
        auth_key_validation::dependencies(&state.auth_key_validation, &ports, users.as_deref());
    validation.spend = &spend;
    validation.teams = Some(&teams);
    let configured_master = ConfiguredMaster::Text(master_key.clone());
    let dependencies = MasterDatabaseDependencies {
        master_key: &configured_master,
        enable_jwt_auth: slot.enable_jwt_auth,
        resolver: resolver_ref,
        cache: cache_ref,
        validation: &validation,
    };
    Box::pin(resolve_with_state(&dependencies, stage_request))
        .await
        .map_err(StageFailure::ResolvedKey)
}

fn is_master_credential(
    presented: Option<&SecretString>,
    master_key: &SecretString,
) -> Result<bool, StageFailure> {
    let Some(credential) = presented else {
        return Ok(false);
    };
    let digest = hash_token(credential.expose_secret());
    let found = master_key_admin_auth(&digest, Some(master_key), LITELLM_PROXY_ADMIN_NAME)
        .map_err(|error| {
            StageFailure::KeyLookup(Box::new(other_message_exception(&error.to_string())))
        })?;
    Ok(found.is_some())
}

// The master branch is LiteLLM's master record; a virtual key projects exactly as the older lookup projected it.
pub(crate) fn project(
    token: &UserAPIKeyAuth,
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
    let principal = principal_from_key(token, projection);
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

// The master record's principal keeps the stable subject main gave it, whatever request projected it.
pub(crate) fn master_context(token: &UserAPIKeyAuth) -> Option<AuthContext> {
    if !is_master_record(token) {
        return None;
    }
    Some(project(token, None, true))
}

// B870's store resolves the key and hands back its own record; its failure translation is B757's.
pub(crate) async fn resolver_for(state: &Arc<ServerState>) -> Option<Arc<dyn MasterKeyResolver>> {
    let _installed = AuthKeyLookupSlot::install(state).await;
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

// Check 6's team read over the database lookup: a row becomes the snapshot the stage applies, and an HTTP failure becomes the token fallback.
pub(crate) struct DatabaseTeams {
    pub(crate) state: Arc<ServerState>,
    pub(crate) tasks: TaskTracker,
}

#[async_trait]
impl ValidationTeamSource for DatabaseTeams {
    async fn get(&self, team_id: &str) -> Result<ValidationTeamLookup, AuthFailure> {
        let Some(ports) = self.state.virtual_key_auth.central_ports.install(
            &self.state,
            || routed_stores(&self.state),
            &self.tasks,
        ) else {
            return Ok(ValidationTeamLookup::HttpFailure);
        };
        // check 6 calls get_team_object with every flag at its default
        let request = TeamRequest {
            team_id,
            source: LookupSource::CacheThenDatabase,
            team_id_upsert: bool::default(),
        };
        match get_team_object(&ports.team_lookup, request).await {
            Ok(team) => Ok(ValidationTeamLookup::Found(Box::new(TeamSnapshot {
                metadata: team.team.fields.base.metadata.map(Payload),
                object_permission: team.team.fields.object_permission,
            }))),
            Err(error) if error.http().is_some() => Ok(ValidationTeamLookup::HttpFailure),
            Err(error) => Err(AuthFailure::Other {
                message: error.to_string(),
                param: None,
            }),
        }
    }
}

// The master branch never calls the resolver, so this reports the absent database only if a composition asks for a key without one.
pub(crate) struct MissingResolver;

#[async_trait]
impl MasterKeyResolver for MissingResolver {
    async fn resolve(&self, _hashed_token: &str) -> Result<UserAPIKeyAuth, AuthFailure> {
        Err(AuthFailure::Other {
            message: "No connected db.".to_owned(),
            param: None,
        })
    }
}

// The key lookup installs the cache sink with a database; only a proxy without one keeps this no-op.
struct MissingCache;

impl MasterKeyCacheSink for MissingCache {
    fn schedule(&self, _hashed_token: String, _token: &UserAPIKeyAuth) {}
}
