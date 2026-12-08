use std::sync::{Arc, Mutex, PoisonError};

use betterlite_auth::auth_backend_dispatch::ports::{AgentIdentity, Ports, PortsError};
use betterlite_auth::auth_backend_dispatch::settings::DispatchSettings;
use betterlite_auth::dev_auth_mode::{AuthModeFlags, AuthModeSwitch};
use betterlite_config::sections::jwt_settings::records::RoutingOverride;
use betterlite_config::types::Config;
use secrecy::ExposeSecret as _;

use crate::state::shared::Shared;

// The switches, the mapping settings and the installed ports this stage reads, pinned before the first request.
pub struct Slot {
    settings: DispatchSettings,
    routing_overrides: Option<Vec<RoutingOverride>>,
    pub(crate) database: bool,
    // B8646 builds StoreAgentIdentity from AgentServices and hands it to this slot.
    agent_identity: Option<Arc<dyn AgentIdentity>>,
    installed: Mutex<Ports>,
}

impl Slot {
    #[must_use]
    pub fn new(config: &Config, _shared: &Shared) -> Self {
        let general = &config.sections.auth_backend_dispatch;
        let jwt = &config.sections.jwt_settings;
        Self {
            settings: DispatchSettings {
                flags: AuthModeFlags {
                    enable_jwt_auth: AuthModeSwitch(general.enable_jwt_auth.0),
                    enable_oauth2_auth: AuthModeSwitch(general.enable_oauth2_auth.0),
                    enable_oauth2_proxy_auth: AuthModeSwitch(general.enable_oauth2_proxy_auth.0),
                },
                mapping_configured: jwt.mapping_configured(),
                mapping_ttl: jwt.virtual_keys.virtual_key_mapping_cache_ttl,
            },
            routing_overrides: jwt.routing.routing_overrides.clone(),
            database: database_configured(config),
            agent_identity: None,
            installed: Mutex::new(Ports::default()),
        }
    }

    // A configured validator or mapping without its implementation refuses to start instead of failing later.
    pub fn install(&self, ports: Ports) -> Result<(), PortsError> {
        let mut effective = ports.clone();
        effective.agents = effective.agents.or_else(|| self.agent_identity.clone());
        effective.require(&self.settings)?;
        *self
            .installed
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = ports;
        Ok(())
    }

    // The record's own agent identity, when B8646 installed one, joins the ports the composition supplied.
    #[must_use]
    pub fn ports(&self) -> Ports {
        let mut ports = self
            .installed
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        if ports.agents.is_none() {
            ports.agents = self.agent_identity.clone();
        }
        ports
    }

    #[must_use]
    pub const fn settings(&self) -> &DispatchSettings {
        &self.settings
    }

    #[must_use]
    pub fn routing_overrides(&self) -> Option<&[RoutingOverride]> {
        self.routing_overrides.as_deref()
    }
}

fn database_configured(config: &Config) -> bool {
    let urls = &config.sections.database_urls;
    let config_url = urls.config_url.as_ref();
    let endpoint_url = urls.endpoints.database_url.as_ref();
    config_url.is_some_and(|value| !value.expose_secret().is_empty())
        || endpoint_url.is_some_and(|value| !value.expose_secret().is_empty())
}
