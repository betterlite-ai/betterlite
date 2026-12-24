use std::sync::Arc;

use betterlite_config::sections::user_url_policy::Settings as UserUrlPolicy;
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
