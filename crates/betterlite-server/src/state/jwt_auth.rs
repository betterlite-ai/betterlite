use std::sync::{Arc, PoisonError};

use self::admin::AdminReaders;
use crate::state::auth_key_lookup::Slot as KeySlot;
use crate::state::jwt_provisioning::build::build;
use crate::state::jwt_team_authorization::backend::TeamBackend;
use betterlite_auth::auth_backend_dispatch::errors;
use betterlite_auth::auth_backend_dispatch::ports::{ClaimsVerification, JwtKeyMapping, Ports};
use betterlite_auth::auth_errors::conversion::AuthFailure;
use betterlite_auth::jwt_permissions::role::role_permissions;
use betterlite_config::sections::jwt_settings::Settings;
use betterlite_config::types::Config;
use betterlite_server_management::jwt_auth::backend::Backend;
use betterlite_server_management::jwt_auth::mapping::Mapping;
use betterlite_server_management::jwt_auth::settings::ClaimSettings;
use betterlite_server_management::jwt_auth::verification::{
    Authenticator, JwtAuthentication, VerificationPort,
};
use tokio::sync::Mutex;

use crate::state::ServerState;
use crate::state::shared::Shared;

const VERIFIER_MISSING: &str =
    "general_settings.enable_jwt_auth is set but no JWT verifier was configured";
const KEYS_MISSING: &str =
    "general_settings.enable_jwt_auth is set but no JWKS resolver was configured";

pub struct Slot {
    installed: Mutex<bool>,
}

impl Slot {
    #[must_use]
    pub fn new(_config: &Config, _shared: &Shared) -> Self {
        Self {
            installed: Mutex::new(false),
        }
    }

    pub async fn install(&self, state: &Arc<ServerState>) -> Result<(), Box<AuthFailure>> {
        let mut installed = self.installed.lock().await;
        if *installed || state.auth_backend_dispatch.ports().backend.is_some() {
            *installed = true;
            return Ok(());
        }
        if state.auth_backend_dispatch.database {
            KeySlot::install(state)
                .await
                .ok_or_else(|| errors::missing("JWT database services could not be installed"))?;
        }
        if state.jwt_key_resolution.settings.mapping_configured() {
            key_resolution::install(state).await?;
        }
        let server = Arc::clone(state);
        let ports = state
            .auth_key_lookup
            .tasks
            .spawn_blocking(move || compose(&server))
            .await
            .map_err(|error| errors::missing(&error.to_string()))??;
        state
            .auth_backend_dispatch
            .install(ports)
            .map_err(|error| errors::missing(&error.to_string()))?;
        *installed = true;
        drop(installed);
        Ok(())
    }
}

// JWTAuthManager.authenticate_jwt's verifier over the JWKS source, for the builder and the MCP identity reads alike
pub(crate) fn authenticator(
    state: &ServerState,
    settings: &Settings,
) -> Result<Arc<dyn Authenticator>, Box<AuthFailure>> {
    let authenticator: Arc<dyn Authenticator> = Arc::new(JwtAuthentication {
        verifier: state
            .jwt_verification
            .verifier
            .clone()
            .ok_or_else(|| errors::missing(VERIFIER_MISSING))?,
        source: state
            .jwt_keys
            .resolver
            .clone()
            .ok_or_else(|| errors::missing(KEYS_MISSING))?,
        settings: ClaimSettings::from_config(settings),
        oidc_userinfo_enabled: settings.userinfo.oidc_userinfo_enabled,
    });
    Ok(authenticator)
}

fn compose(state: &Arc<ServerState>) -> Result<Ports, Box<AuthFailure>> {
    let settings = Arc::new(state.jwt_permissions.settings.clone());
    let claims = ClaimSettings::from_config(&settings);
    let authenticator = authenticator(state, &settings)?;
    let mut installed = state.auth_backend_dispatch.ports();
    dispatch::complete(state, &mut installed)?;
    let backend = backend(state, &settings, claims, &authenticator, &installed)?;
    let mapping = mapping(state, &settings)?;
    let verification = mapping
        .as_ref()
        .map(|_mapping| -> Arc<dyn ClaimsVerification> {
            Arc::new(VerificationPort(authenticator))
        });
    Ok(Ports {
        backend: Some(Arc::new(backend)),
        mapping,
        agents: installed.agents,
        verification,
        users: installed.users,
        projects: installed.projects,
        models: installed.models,
        budgets: installed.budgets,
    })
}

fn mapping(
    state: &Arc<ServerState>,
    settings: &Arc<Settings>,
) -> Result<Option<Arc<dyn JwtKeyMapping>>, Box<AuthFailure>> {
    if !settings.mapping_configured() {
        return Ok(None);
    }
    let resolved = state
        .jwt_key_resolution
        .services
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    let Some(services) = resolved else {
        return Err(errors::missing(
            "litellm_jwtauth virtual key mapping is configured but its resolution services were not installed",
        ));
    };
    Ok(Some(Arc::new(Mapping {
        settings: Arc::clone(settings),
        source: services.source.clone(),
        cache: Arc::clone(&services.cache),
        identity: Arc::clone(&services.identity),
        keys: Arc::clone(&services.keys),
        mappings: Arc::clone(&services.mappings),
    })))
}

fn backend(
    state: &Arc<ServerState>,
    settings: &Arc<Settings>,
    claims: ClaimSettings,
    authenticator: &Arc<dyn Authenticator>,
    installed: &Ports,
) -> Result<Backend, Box<AuthFailure>> {
    let permissions = role_permissions(state.jwt_permissions.role_permissions.as_deref())
        .map_err(|error| errors::missing(&error.to_string()))?;
    let built = build(state)?;
    let team = state.jwt_team_authorization.compose(state, &built);
    Ok(Backend {
        settings: Arc::clone(settings),
        claims,
        authentication: Arc::clone(authenticator),
        agents: installed.agents.clone(),
        agent_lookup: None,
        team: Arc::<TeamBackend>::clone(&team),
        attach: Some(team),
        users: Some(Arc::new(AdminReaders(built.users))),
        admin_identity: None,
        permissions,
        database: state.auth_backend_dispatch.database,
    })
}

mod admin;
mod dispatch;
mod key_resolution;
mod tests;
