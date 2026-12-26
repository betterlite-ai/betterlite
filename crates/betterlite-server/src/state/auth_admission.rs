pub mod decryption;

use std::sync::Arc;

use betterlite_auth::auth_admission::ports::{ManagedAdmission, TenantDestinations};
use betterlite_config::types::Config;
use betterlite_core::api::request_setup_options::{
    RandomSessionIds, RequestSetupOptions, RequestSetupSettings,
};
use betterlite_logging::otel::logger_runtime::LoggerRuntime;
use betterlite_server_ops::cache_settings_read::route::stored_cipher;

use self::decryption::StoredDecryption;
use crate::app::callbacks::telemetry::otel_v2_enabled;
use crate::app::callbacks::tenant_destinations::TenantDestinationAdapter;
use crate::state::shared::Shared;

// The admission stage's ports; None means this server has no store or exporter behind that capability.
pub struct Slot {
    pub managed: Option<Arc<dyn ManagedAdmission>>,
    pub destinations: Option<Arc<dyn TenantDestinations>>,
}

impl Slot {
    // the adapter seeds over the callback catalog's runtime, which is None only when its build failed and startup stops
    #[must_use]
    pub fn new(config: &Config, shared: &Shared, runtime: Option<&Arc<LoggerRuntime>>) -> Self {
        let Some(built) = runtime else {
            return Self {
                managed: None,
                destinations: None,
            };
        };
        // B1109 reads only these three fields from their real sources, so request_intake's settings would seed nothing
        let settings = RequestSetupSettings {
            callback_disabling: config.sections.request_setup_options.callback_disabling,
            missing_session_id: config
                .sections
                .request_metadata_safety
                .missing_session_id
                .clone(),
            otel_v2_enabled: otel_v2_enabled(&shared.environment),
            default_team_settings: Vec::new(),
            allowed_hosts: config
                .sections
                .provider_url_destination
                .allowed_hosts
                .clone(),
        };
        let adapter = TenantDestinationAdapter {
            setup: RequestSetupOptions {
                settings,
                session_ids: RandomSessionIds,
                decryption: StoredDecryption {
                    cipher: stored_cipher(config.general_settings.cipher.clone()),
                },
                environment: shared.environment.clone(),
            },
            runtime: Arc::clone(built),
        };
        Self {
            managed: None,
            destinations: Some(Arc::new(adapter)),
        }
    }
}
