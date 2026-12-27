use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_config::sections::provider_url_destination::Settings as Destinations;
use betterlite_config::sections::user_url_policy::Settings;
use betterlite_config::tls::{TlsPolicy, Verification};
use betterlite_config::types::Config;
use betterlite_core::api::request_intake::settings::PlaintextDecryption;
use betterlite_core::api::request_setup_options::{RequestSetupOptions, RequestSetupSettings};
use betterlite_http::user_url::fetch::UserUrlFetcher;
use betterlite_http::user_url::validate::{SystemResolver, UrlValidator, UserUrlPolicySource};

use super::RuntimeOverrides;

pub struct LiveUserUrlPolicy {
    overrides: Arc<RuntimeOverrides>,
    startup: Settings,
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

impl RuntimeOverrides {
    #[must_use]
    pub fn user_urls(
        self: &Arc<Self>,
        config: &Config,
        environment: &BTreeMap<String, String>,
    ) -> UserUrlFetcher<SystemResolver> {
        let (validator, _) = self.user_url_validator(config, environment);
        UserUrlFetcher {
            validator,
            validation: config.sections.user_url_policy.user_url_validation,
        }
    }

    #[must_use]
    pub fn user_url_validator(
        self: &Arc<Self>,
        config: &Config,
        environment: &BTreeMap<String, String>,
    ) -> (UrlValidator<SystemResolver>, Verification) {
        // Use the outbound client's default TLS policy. Pin the address if verification cannot be established.
        let verification = TlsPolicy::resolve(config, environment, None)
            .map_or(Verification::Disabled, |tls| tls.verification);
        let source = Arc::new(LiveUserUrlPolicy {
            overrides: Arc::clone(self),
            startup: config.sections.user_url_policy.clone(),
        });
        let validator = UrlValidator::live(SystemResolver, source, &verification);
        (validator, verification)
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
