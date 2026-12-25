use std::sync::{Arc, PoisonError, RwLock, RwLockReadGuard};

use betterlite_config::sections::provider_url_destination::pattern::AllowedDestination;
use betterlite_config::sections::user_url_policy::Settings as UserUrlPolicy;
use betterlite_core::api::request_setup_options::RequestSetupOptions;
use betterlite_http::user_url::validate::UserUrlPolicySource;

use super::RuntimeOverrides;

mod tests;

// _apply_ssrf_general_settings sets each field only when the row has it, so the other one keeps the config value
pub struct LiveUserUrlPolicy {
    pub overrides: Arc<RuntimeOverrides>,
    pub startup: UserUrlPolicy,
}

impl UserUrlPolicySource for LiveUserUrlPolicy {
    fn current(&self) -> UserUrlPolicy {
        UserUrlPolicy {
            user_url_validation: self
                .overrides
                .user_url_validation()
                .unwrap_or(self.startup.user_url_validation),
            user_url_allowed_hosts: self
                .overrides
                .user_url_allowed_hosts()
                .unwrap_or_else(|| self.startup.user_url_allowed_hosts.clone()),
        }
    }
}

// provider_url_destination_allowed_hosts for the tenant destination check: a stored row's list, else the config file's
#[derive(Default)]
pub struct LiveProviderHosts {
    pub overrides: Arc<RuntimeOverrides>,
    pub startup: Vec<AllowedDestination>,
}

impl LiveProviderHosts {
    // a request setup keeps a copy of the list, so a changed list replaces that copy before the request reads it
    pub fn refresh<'setup, Ids, Decryption, Environment>(
        &self,
        setup: &'setup RwLock<RequestSetupOptions<Ids, Decryption, Environment>>,
    ) -> RwLockReadGuard<'setup, RequestSetupOptions<Ids, Decryption, Environment>> {
        let current = self
            .overrides
            .provider_url_allowed_hosts()
            .unwrap_or_else(|| self.startup.clone());
        let held = setup.read().unwrap_or_else(PoisonError::into_inner);
        if held.settings.allowed_hosts == current {
            return held;
        }
        drop(held);
        setup
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .settings
            .allowed_hosts = current;
        setup.read().unwrap_or_else(PoisonError::into_inner)
    }
}
