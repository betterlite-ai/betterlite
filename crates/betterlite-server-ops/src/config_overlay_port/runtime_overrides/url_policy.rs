use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_config::sections::provider_url_destination::Settings as Destinations;
use betterlite_config::sections::user_url_policy::Settings;
use betterlite_core::api::request_intake::settings::PlaintextDecryption;
use betterlite_core::api::request_setup_options::{RequestSetupOptions, RequestSetupSettings};
use betterlite_http::user_url::validate::UserUrlPolicySource;

use super::RuntimeOverrides;

pub struct LiveUserUrlPolicy {
    pub(super) overrides: Arc<RuntimeOverrides>,
    pub(super) startup: Settings,
}

impl UserUrlPolicySource for LiveUserUrlPolicy {
    fn validation(&self) -> bool {
        self.overrides
            .user_url_validation()
            .unwrap_or(self.startup.user_url_validation)
    }

    fn allowed_hosts(&self) -> Vec<String> {
        self.overrides
            .user_url_allowed_hosts()
            .unwrap_or_else(|| self.startup.user_url_allowed_hosts.clone())
    }
}

pub(crate) type CallbackSetup =
    RequestSetupOptions<(), PlaintextDecryption, BTreeMap<String, String>>;

pub struct LiveProviderHosts {
    pub startup: Destinations,
    pub overrides: Arc<RuntimeOverrides>,
}

pub(crate) fn callbacks(policy: Option<&LiveProviderHosts>) -> CallbackSetup {
    let allowed_hosts = policy.map_or_else(Vec::new, |hosts| {
        hosts
            .overrides
            .provider_url_allowed_hosts()
            .unwrap_or_else(|| hosts.startup.allowed_hosts.clone())
    });
    RequestSetupOptions {
        settings: RequestSetupSettings {
            callback_disabling: false,
            missing_session_id: None,
            otel_v2_enabled: false,
            default_team_settings: Vec::new(),
            allowed_hosts,
        },
        session_ids: (),
        decryption: PlaintextDecryption,
        environment: BTreeMap::new(),
    }
}

mod tests;
