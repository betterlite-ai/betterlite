use std::sync::Arc;

use betterlite_auth::auth_model_grants::access_source::AgentAccessSource;
use betterlite_config::types::Config;

use crate::app::agents::auth_ports::access_source::RegistryAgentAccess;
use crate::app::agents::services::AgentServices;
use crate::state::shared::Shared;

pub struct Slot {
    // B8646's registry-backed source; B732 reads it when it builds the agent grant checks
    pub source: Option<Arc<dyn AgentAccessSource>>,
    pub enforce_fallback_model_access: bool,
}

impl Slot {
    #[must_use]
    pub fn new(config: &Config, shared: &Shared) -> Self {
        let services = AgentServices::new(config, shared);
        Self {
            source: Some(Arc::new(RegistryAgentAccess::new(&services))),
            enforce_fallback_model_access: config
                .sections
                .auth_model_grants
                .enforce_fallback_model_access,
        }
    }
}
