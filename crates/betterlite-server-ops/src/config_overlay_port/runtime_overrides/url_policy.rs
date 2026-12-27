use std::sync::Arc;

use betterlite_config::sections::user_url_policy::Settings;
use betterlite_config::tls::Verification;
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
    pub fn user_urls(self: &Arc<Self>, startup: &Settings) -> UserUrlFetcher<SystemResolver> {
        let source = Arc::new(LiveUserUrlPolicy {
            overrides: Arc::clone(self),
            startup: startup.clone(),
        });
        UserUrlFetcher {
            validator: UrlValidator::live(SystemResolver, source, &Verification::Enabled),
            validation: startup.user_url_validation,
        }
    }
}

mod tests;
