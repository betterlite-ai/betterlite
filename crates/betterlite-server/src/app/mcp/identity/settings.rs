mod tests;
use crate::app::mcp::core::McpCore;
use crate::state::shared::Shared;
use betterlite_config::types::Config;
use betterlite_error::proxy_enums::special_proxy_strings::LITELLM_PROXY_ADMIN_NAME;
use betterlite_server_mcp::mcp::active_subjects::ActiveSubjectSettings;
use betterlite_server_mcp::mcp::bridge_prepare::BridgeMintSettings;
use betterlite_server_mcp::mcp::live_admission::LiveAdmissionSettings;
use betterlite_server_mcp::mcp::request_admission::RequestAdmissionSettings;
use betterlite_server_mcp::mcp::request_admission::derived_keys::DerivedKeys;
use betterlite_server_mcp::mcp::transport_checks::gates::jwt_client_field_set;
use std::sync::Arc;
pub(super) struct Settings {
    pub active: ActiveSubjectSettings,
    pub live: LiveAdmissionSettings,
    pub bridge: BridgeMintSettings,
    pub request: RequestAdmissionSettings,
}
pub(super) fn load(core: &McpCore, config: &Config, shared: &Shared) -> Settings {
    let sections = &config.sections;
    let jwt = &sections.jwt_settings;
    let master_key = &config.general_settings.master_key;
    let admin_name = LITELLM_PROXY_ADMIN_NAME.to_owned();
    // At startup the live overlay and the loaded snapshot agree. Never block a runtime thread on the overlay lock.
    let client_field = shared.general_settings.state.config.try_lock().map_or_else(
        |_| jwt_client_field_set(&shared.proxy_config.general_settings),
        |snapshot| jwt_client_field_set(&snapshot.general_settings),
    );
    Settings {
        active: ActiveSubjectSettings {
            master_key: master_key.clone(),
            admin_name: admin_name.clone(),
            custom_auth: sections.custom_auth.callable.is_some(),
            oidc_userinfo_enabled: jwt.userinfo.oidc_userinfo_enabled,
            global_issuer: core.settings.jwt_issuer.clone(),
            issuers: jwt
                .routing
                .issuers
                .iter()
                .flatten()
                .map(|entry| entry.issuer.clone())
                .collect(),
            cli_token_hours: sections.session_token_codec.cli_expiration_hours,
        },
        live: LiveAdmissionSettings {
            master_key: master_key.clone(),
            admin_name,
        },
        bridge: BridgeMintSettings {
            master_key: master_key.clone(),
            jwt_client_field_set: client_field,
            derived_keys: Arc::new(DerivedKeys::default()),
        },
        request: RequestAdmissionSettings {
            master_key: master_key.clone(),
            signing: sections.mcp_bearer_credentials.clone(),
            client_side_auth_header_name: sections.mcp_client_side_auth.header_name.clone(),
        },
    }
}
