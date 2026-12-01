use std::sync::Arc;

use betterlite_config::sections::auth_headers::Settings;
use betterlite_config::sections::jwt_settings::records::RoutingOverride;
use betterlite_config::types::Config;

use crate::state::shared::Shared;

// Pinned at startup; the auth-headers stage reads the configured names, endpoints and mode switches.
#[derive(Clone, Debug)]
pub struct Slot {
    pub settings: Arc<Settings>,
    pub server_root_path: String,
    pub routing_overrides: Option<Vec<RoutingOverride>>,
}

impl Slot {
    #[must_use]
    pub fn new(config: &Config, _shared: &Shared) -> Self {
        Self {
            settings: Arc::new(config.sections.auth_headers.clone()),
            server_root_path: config
                .sections
                .pass_through_registry
                .server_root_path
                .clone(),
            routing_overrides: config
                .sections
                .jwt_settings
                .routing
                .routing_overrides
                .clone(),
        }
    }
}
