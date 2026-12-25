use betterlite_auth::auth_context_sources::sso::{SsoConfiguration, has_user_setup_sso};
use betterlite_config::types::Config;
use betterlite_server_management::ui_discovery::UiDiscoveryInputs;

use crate::login_form::should_hide_credentials_hint;

pub(crate) fn discovery_inputs(config: &Config) -> UiDiscoveryInputs {
    let sections = &config.sections;
    let sso = SsoConfiguration::from(&sections.auth_context_sources);
    UiDiscoveryInputs {
        settings: sections.ui_discovery.clone(),
        server_root_path: sections.request_root_paths.server_root_path.clone(),
        proxy_base_url: sections.proxy_base_url.proxy_base_url.clone(),
        sso_configured: has_user_setup_sso(&sso),
        hide_default_credentials_hint: should_hide_credentials_hint(&sections.login_form),
        workers: Vec::new(),
    }
}
