use serde::Deserialize;

use crate::loader::{ConfigError, EnvironmentLookup};
use crate::sections::Section;
use crate::sections::settings::JsonValue;

mod tests;

#[derive(Debug, Default, Deserialize)]
pub struct Raw {
    #[serde(default)]
    general_settings: RawGeneral,
}

#[derive(Debug, Default, Deserialize)]
struct RawGeneral {
    // LiteLLM reads each switch with `is True`, so any other shape, a string included, keeps it off
    #[serde(default)]
    enable_jwt_auth: JsonValue,
    #[serde(default)]
    enable_oauth2_auth: JsonValue,
    #[serde(default)]
    enable_oauth2_proxy_auth: JsonValue,
}

// A switch LiteLLM reads with `is True`; the wrapper keeps this section inside clippy's two-bool struct limit.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AuthSwitch(pub bool);

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Settings {
    pub enable_jwt_auth: AuthSwitch,
    pub enable_oauth2_auth: AuthSwitch,
    pub enable_oauth2_proxy_auth: AuthSwitch,
}

impl Section for Raw {
    type Settings = Settings;

    fn convert<L>(self, _lookup: &L) -> Result<Self::Settings, ConfigError>
    where
        L: EnvironmentLookup,
    {
        let general = self.general_settings;
        Ok(Settings {
            enable_jwt_auth: AuthSwitch(matches!(general.enable_jwt_auth, JsonValue::Bool(true))),
            enable_oauth2_auth: AuthSwitch(matches!(
                general.enable_oauth2_auth,
                JsonValue::Bool(true)
            )),
            enable_oauth2_proxy_auth: AuthSwitch(matches!(
                general.enable_oauth2_proxy_auth,
                JsonValue::Bool(true)
            )),
        })
    }
}
