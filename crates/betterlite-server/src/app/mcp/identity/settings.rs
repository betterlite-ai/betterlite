mod tests;

use std::sync::Arc;

use betterlite_config::sections::settings::{Section, SettingsStore};
use betterlite_config::types::Config;
use betterlite_error::proxy_enums::special_proxy_strings::LITELLM_PROXY_ADMIN_NAME;
use betterlite_server_mcp::mcp::active_subjects::ActiveSubjectSettings;
use betterlite_server_mcp::mcp::bridge_prepare::BridgeMintSettings;
use betterlite_server_mcp::mcp::live_admission::LiveAdmissionSettings;
use betterlite_server_mcp::mcp::request_admission::RequestAdmissionSettings;
use betterlite_server_mcp::mcp::request_admission::derived_keys::DerivedKeys;
use betterlite_server_mcp::mcp::transport_checks::gates::jwt_client_field_set;

use crate::app::mcp::core::settings::McpSettings;
use crate::routing::fallback_attempts::document_settings;

// the proxy_server globals MCPRequestHandler reads, filled once from the loaded config
pub struct IdentitySettings {
    pub subjects: ActiveSubjectSettings,
    pub live: LiveAdmissionSettings,
    pub request: RequestAdmissionSettings,
    pub bridge: BridgeMintSettings,
    // request admission and the bridge mint hold this one cache, so a master-key KDF runs once per generation
    pub derived_keys: Arc<DerivedKeys>,
}

impl IdentitySettings {
    #[must_use]
    pub fn new(core: &McpSettings, config: &Config) -> Self {
        let sections = &config.sections;
        let master_key = &config.general_settings.master_key;
        let mut general_settings = SettingsStore::from(Section::GeneralSettings);
        general_settings.load_yaml(document_settings(&config.document.general_settings));
        let derived_keys = Arc::new(DerivedKeys::default());
        Self {
            subjects: subject_settings(core, config),
            live: LiveAdmissionSettings {
                master_key: master_key.clone(),
                admin_name: LITELLM_PROXY_ADMIN_NAME.to_owned(),
            },
            request: RequestAdmissionSettings {
                master_key: master_key.clone(),
                signing: sections.mcp_bearer_credentials.clone(),
                client_side_auth_header_name: sections.mcp_client_side_auth.header_name.clone(),
            },
            bridge: BridgeMintSettings {
                master_key: master_key.clone(),
                jwt_client_field_set: jwt_client_field_set(&general_settings),
                derived_keys: Arc::clone(&derived_keys),
            },
            derived_keys,
        }
    }
}

// B4658's reads: the master key, the custom auth switch, the JWT issuers and the CLI token lifetime
fn subject_settings(core: &McpSettings, config: &Config) -> ActiveSubjectSettings {
    let sections = &config.sections;
    let jwt = &sections.jwt_settings;
    ActiveSubjectSettings {
        master_key: config.general_settings.master_key.clone(),
        admin_name: LITELLM_PROXY_ADMIN_NAME.to_owned(),
        custom_auth: sections.custom_auth.callable.is_some(),
        oidc_userinfo_enabled: jwt.userinfo.oidc_userinfo_enabled,
        global_issuer: core.jwt_issuer.clone(),
        issuers: jwt
            .routing
            .issuers
            .iter()
            .flatten()
            .map(|entry| entry.issuer.clone())
            .collect(),
        cli_token_hours: sections.session_token_codec.cli_expiration_hours,
    }
}
