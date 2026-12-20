use std::collections::BTreeMap;

use betterlite_auth::auth_context_sources::sso::{SsoConfiguration, has_user_setup_sso};
use betterlite_config::loader::ConfigLoader;
use betterlite_oracle_helper_api::error::OrHelperError as _;
use betterlite_oracle_helper_api::helper::{Helper, HelperResult};
use betterlite_server_management::login_form::should_hide_credentials_hint;
use betterlite_server_management::ui_discovery::{UiDiscovery, UiDiscoveryInputs};
use serde::Deserialize;

pub(crate) struct Op;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Input {
    environment: BTreeMap<String, String>,
    general_settings: serde_json::Value,
}

impl Helper for Op {
    type Input = Input;

    fn run(input: &Self::Input) -> HelperResult {
        // the case hands the general_settings mapping as JSON, which is a YAML flow mapping too
        let source = format!("general_settings: {}", input.general_settings);
        let config = ConfigLoader {
            lookup: input.environment.clone(),
        }
        .load(&source)
        .or_config_error()?;
        let sso = SsoConfiguration::from(&config.sections.auth_context_sources);
        let inputs = UiDiscoveryInputs {
            settings: config.sections.ui_discovery.clone(),
            server_root_path: config.sections.request_root_paths.server_root_path.clone(),
            proxy_base_url: config.sections.proxy_base_url.proxy_base_url.clone(),
            sso_configured: has_user_setup_sso(&sso),
            hide_default_credentials_hint: should_hide_credentials_hint(
                &config.sections.login_form,
            ),
            workers: Vec::new(),
        };
        serde_json::to_value(UiDiscovery::new(inputs).response()).or_value_error()
    }
}
