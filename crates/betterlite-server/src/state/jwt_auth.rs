use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, PoisonError};

use betterlite_auth::auth_backend_dispatch::errors;
use betterlite_auth::auth_backend_dispatch::ports::{ClaimsVerification, JwtKeyMapping, Ports};
use betterlite_auth::auth_errors::conversion::AuthFailure;
use betterlite_auth::jwt_permissions::role::role_permissions;
use betterlite_config::sections::jwt_settings::Settings;
use betterlite_config::types::Config;
use betterlite_server_management::jwt_auth::backend::Backend;
use betterlite_server_management::jwt_auth::mapping::Mapping;
use betterlite_server_management::jwt_auth::settings::ClaimSettings;
use betterlite_server_management::jwt_auth::team::MissingTeamStage;
use betterlite_server_management::jwt_auth::verification::{
    Authenticator, JwtAuthentication, VerificationPort,
};

use crate::state::ServerState;
use crate::state::shared::Shared;

const VERIFIER_MISSING: &str =
    "general_settings.enable_jwt_auth is set but no JWT verifier was configured";
const KEYS_MISSING: &str =
    "general_settings.enable_jwt_auth is set but no JWKS resolver was configured";

// The B875 ports the JWT stage reads, composed once from the state every request already shares.
pub struct Slot {
    installed: AtomicBool,
}

impl Slot {
    #[must_use]
    pub const fn new(_config: &Config, _shared: &Shared) -> Self {
        Self {
            installed: AtomicBool::new(false),
        }
    }

    // The first JWT request composes the ports; a later one reuses what the dispatch slot accepted.
    pub fn install(&self, state: &Arc<ServerState>) -> Result<(), Box<AuthFailure>> {
        if self.installed.load(Ordering::Acquire) {
            return Ok(());
        }
        // a backend another composition installed is the dispatch's answer, and this slot leaves it alone
        if state.auth_backend_dispatch.ports().backend.is_some() {
            self.installed.store(true, Ordering::Release);
            return Ok(());
        }
        let ports = compose(state)?;
        state
            .auth_backend_dispatch
            .install(ports)
            .map_err(|error| errors::missing(&error.to_string()))?;
        self.installed.store(true, Ordering::Release);
        Ok(())
    }
}

// authorize_jwt's collaborators: the verifier, the claim settings, the permission list and, when configured, the mapping.
fn compose(state: &Arc<ServerState>) -> Result<Ports, Box<AuthFailure>> {
    let settings = Arc::new(state.jwt_permissions.settings.clone());
    let claims = ClaimSettings::from_config(&settings);
    let authenticator = authentication(state, &settings, claims.clone())?;
    let permissions = role_permissions(state.jwt_permissions.role_permissions.as_deref())
        .map_err(|error| errors::missing(&error.to_string()))?;
    // B8646 hands its agent identity to the dispatch slot; the backend reads the same port so the
    // managed-agent checks run, and every other collaborator the slot already holds stays installed.
    let installed = state.auth_backend_dispatch.ports();
    let backend = Backend {
        settings: Arc::clone(&settings),
        claims,
        authentication: Arc::clone(&authenticator),
        agents: installed.agents.clone(),
        agent_lookup: None,
        team: Arc::new(MissingTeamStage),
        attach: None,
        users: None,
        admin_identity: None,
        permissions,
        database: state.auth_backend_dispatch.database,
    };
    let mapping = mapping(state, &settings)?;
    let verification = mapping
        .as_ref()
        .map(|_mapping| Arc::new(VerificationPort(authenticator)) as Arc<dyn ClaimsVerification>);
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

// The dispatch's Authenticator: the configured verifier, the JWKS resolver it reads and the claim settings.
fn authentication(
    state: &Arc<ServerState>,
    settings: &Settings,
    claims: ClaimSettings,
) -> Result<Arc<dyn Authenticator>, Box<AuthFailure>> {
    let verifier = state
        .jwt_verification
        .verifier
        .clone()
        .ok_or_else(|| errors::missing(VERIFIER_MISSING))?;
    let resolver = state
        .jwt_keys
        .resolver
        .clone()
        .ok_or_else(|| errors::missing(KEYS_MISSING))?;
    let authenticator: Arc<dyn Authenticator> = Arc::new(JwtAuthentication {
        verifier,
        source: resolver,
        settings: claims,
        oidc_userinfo_enabled: settings.userinfo.oidc_userinfo_enabled,
    });
    Ok(authenticator)
}

// B766's mapping runs over the services its slot owns; a configured mapping without them is a named refusal.
fn mapping(
    state: &Arc<ServerState>,
    settings: &Arc<Settings>,
) -> Result<Option<Arc<dyn JwtKeyMapping>>, Box<AuthFailure>> {
    if !settings.mapping_configured() {
        return Ok(None);
    }
    let services = state
        .jwt_key_resolution
        .services
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    let Some(services) = services else {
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
