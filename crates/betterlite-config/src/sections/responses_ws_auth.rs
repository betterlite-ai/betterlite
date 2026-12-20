use serde::Deserialize;

use crate::loader::{ConfigError, EnvironmentLookup};
use crate::sections::Section;
use crate::sections::auth_backend_dispatch::AuthSwitch;

mod tests;

#[derive(Debug, Default, Deserialize)]
pub struct Raw {
    #[serde(default)]
    general_settings: General,
}

#[derive(Debug, Default, Deserialize)]
struct General {
    enable_jwt_auth: Option<bool>,
    enable_oauth2_auth: Option<bool>,
    enable_oauth2_proxy_auth: Option<bool>,
    custom_auth_run_common_checks: Option<bool>,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct Settings {
    pub enable_jwt_auth: AuthSwitch,
    pub enable_oauth2_auth: AuthSwitch,
    pub enable_oauth2_proxy_auth: AuthSwitch,
    pub custom_auth_run_common_checks: bool,
}

impl Section for Raw {
    type Settings = Settings;

    fn convert<L: EnvironmentLookup>(self, _lookup: &L) -> Result<Settings, ConfigError> {
        let general = self.general_settings;
        Ok(Settings {
            enable_jwt_auth: AuthSwitch(general.enable_jwt_auth.unwrap_or_default()),
            enable_oauth2_auth: AuthSwitch(general.enable_oauth2_auth.unwrap_or_default()),
            enable_oauth2_proxy_auth: AuthSwitch(
                general.enable_oauth2_proxy_auth.unwrap_or_default(),
            ),
            custom_auth_run_common_checks: general
                .custom_auth_run_common_checks
                .unwrap_or_default(),
        })
    }
}
