mod decryption;
use self::decryption::Decrypt;
use crate::state::request_intake::tenant::LiveTenantDestinations;
use betterlite_logging::otel::logger_runtime::LoggerRuntime;
use betterlite_server_ops::cache_settings_read::route::stored_cipher;
use std::sync::Arc;

use betterlite_auth::auth_admission::ports::{ManagedAdmission, TenantDestinations};
use betterlite_config::types::Config;
use betterlite_server_ops::managed_admission_port::{AgentAdmission, SharedLookup};

use crate::app::agents::services::AgentServices;
use crate::state::shared::Shared;

// Even without a database the registry distinguishes plain agents from managed ones.
pub struct Slot {
    pub managed: Option<Arc<dyn ManagedAdmission>>,
    pub destinations: Option<Arc<dyn TenantDestinations>>,
}

impl Slot {
    #[must_use]
    pub fn new(config: &Config, shared: &Shared, runtime: Option<Arc<LoggerRuntime>>) -> Self {
        let services = AgentServices::new(config, shared);
        Self {
            managed: Some(Arc::new(AgentAdmission {
                registry: Arc::clone(&services.agents.registry),
                access: services.access,
                read_through: SharedLookup(Arc::clone(&services.agents.read_through)),
                store: services.store,
            })),
            destinations: runtime.map(|runtime| -> Arc<dyn TenantDestinations> {
                let cipher = stored_cipher(config.general_settings.cipher.clone());
                Arc::new(LiveTenantDestinations::new(
                    config,
                    shared,
                    runtime,
                    Decrypt(cipher),
                ))
            }),
        }
    }
}
