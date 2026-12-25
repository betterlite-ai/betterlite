use std::sync::{Arc, Mutex as SyncMutex, PoisonError};

use self::admin::AdminReaders;
use crate::app::agents::auth_ports::jwt_agents::RegistryJwtAgents;
use crate::state::auth_key_lookup::Slot as KeySlot;
use crate::state::jwt_provisioning::build::build;
use crate::state::jwt_team_authorization::backend::TeamBackend;
use betterlite_auth::auth_backend_dispatch::errors;
use betterlite_auth::auth_backend_dispatch::ports::{
    AuthBackend, ClaimsVerification, JwtKeyMapping, Ports,
};
use betterlite_auth::auth_errors::conversion::AuthFailure;
use betterlite_auth::jwt_permissions::role::role_permissions;
use betterlite_config::sections::jwt_settings::Settings;
use betterlite_config::types::Config;
use betterlite_server_management::jwt_auth::backend::Backend;
use betterlite_server_management::jwt_auth::identity::{ClaimReaders, ObjectReaders};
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
    // the builder itself, so the MCP credential reads can run authorize_jwt without provisioning
    builder: SyncMutex<Option<Arc<Backend>>>,
}

impl Slot {
    #[must_use]
    pub fn new(_config: &Config, _shared: &Shared) -> Self {
        Self {
            installed: Mutex::new(false),
            builder: SyncMutex::new(None),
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
        let (ports, builder) = state
            .auth_key_lookup
            .tasks
            .spawn_blocking(move || compose(&server))
            .await
            .map_err(|error| errors::missing(&error.to_string()))??;
        state
            .auth_backend_dispatch
            .install(ports)
            .map_err(|error| errors::missing(&error.to_string()))?;
        *self.builder.lock().unwrap_or_else(PoisonError::into_inner) = Some(builder);
        *installed = true;
        drop(installed);
        Ok(())
    }

    #[must_use]
    pub fn builder(&self) -> Option<Arc<Backend>> {
        self.builder
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

fn compose(state: &Arc<ServerState>) -> Result<(Ports, Arc<Backend>), Box<AuthFailure>> {
    let settings = Arc::new(state.jwt_permissions.settings.clone());
    let claims = ClaimSettings::from_config(&settings);
    let authenticator = authenticator(state, &settings, &claims)?;
    let mut installed = state.auth_backend_dispatch.ports();
    dispatch::complete(state, &mut installed)?;
    let backend = Arc::new(backend(
        state,
        &settings,
        claims,
        &authenticator,
        &installed,
    )?);
    let mapping = mapping(state, &settings)?;
    let verification = mapping
        .as_ref()
        .map(|_mapping| -> Arc<dyn ClaimsVerification> {
            Arc::new(VerificationPort(authenticator))
        });
    let erased: Arc<dyn AuthBackend> = Arc::<Backend>::clone(&backend);
    let ports = Ports {
        backend: Some(erased),
        mapping,
        agents: installed.agents,
        verification,
        users: installed.users,
        projects: installed.projects,
        models: installed.models,
        budgets: installed.budgets,
    };
    Ok((ports, backend))
}

// the verifier and the JWKS resolver the boot installed, over the claim settings
fn authenticator(
    state: &ServerState,
    settings: &Settings,
    claims: &ClaimSettings,
) -> Result<Arc<dyn Authenticator>, Box<AuthFailure>> {
    Ok(Arc::new(JwtAuthentication {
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
        settings: claims.clone(),
        oidc_userinfo_enabled: settings.userinfo.oidc_userinfo_enabled,
    }))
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
    let mut backend = Backend {
        settings: Arc::clone(settings),
        claims,
        authentication: Arc::clone(authenticator),
        agents: installed.agents.clone(),
        agent_lookup: Some(Arc::new(RegistryJwtAgents {
            registry: Arc::clone(&state.shared.agents.registry),
        })),
        team: Arc::<TeamBackend>::clone(&team),
        attach: Some(team),
        users: Some(Arc::new(AdminReaders(built.users))),
        admin_identity: None,
        permissions,
        database: state.auth_backend_dispatch.database,
    };
    // the MCP credential reads skip provisioning, so their admin path loads the claim identity with the same agent lookup
    backend.admin_identity = Some(Arc::new(ClaimReaders {
        settings: Arc::clone(settings),
        readers: ObjectReaders {
            orgs: Arc::clone(&built.services.orgs),
            identity: Arc::clone(&built.services.identity),
            end_users: Arc::clone(&built.services.end_users),
        },
        agents: backend.agent_lookup.clone(),
    }));
    Ok(backend)
}

mod admin;
mod dispatch;
mod key_resolution;
mod tests;
