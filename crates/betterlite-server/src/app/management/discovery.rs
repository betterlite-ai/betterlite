use betterlite_auth::auth_context_sources::sso::{SsoConfiguration, has_user_setup_sso};
use betterlite_config::types::Config;
use betterlite_server_management::ui_discovery::UiDiscoveryInputs;

use crate::login_form::should_hide_credentials_hint;

pub(crate) fn discovery_inputs(config: &Config) -> UiDiscoveryInputs {
    let sections = &config.sections;
    let presence = &sections.sso_presence;
    let sso = SsoConfiguration {
        microsoft_client_id: presence.microsoft_client_id.clone(),
        google_client_id: presence.google_client_id.clone(),
        generic_client_id: presence.generic_client_id.clone(),
        saml_idp_metadata_url: presence.saml_idp_metadata_url.clone(),
        saml_idp_metadata_xml: presence.saml_idp_metadata_xml.clone(),
        google_client_secret: None,
        microsoft_client_secret: None,
        microsoft_tenant: None,
        generic_client_secret: None,
        generic_authorization_endpoint: None,
        generic_token_endpoint: None,
        generic_userinfo_endpoint: None,
    };
    UiDiscoveryInputs {
        settings: sections.ui_discovery.clone(),
        server_root_path: sections.request_root_paths.server_root_path.clone(),
        proxy_base_url: sections.proxy_base_url.proxy_base_url.clone(),
        sso_configured: has_user_setup_sso(&sso),
        hide_default_credentials_hint: should_hide_credentials_hint(&sections.login_form),
        workers: Vec::new(),
    }
}
