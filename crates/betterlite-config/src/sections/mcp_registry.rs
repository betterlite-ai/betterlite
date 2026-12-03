use serde::Deserialize;

use crate::loader::{ConfigError, EnvironmentLookup};
use crate::sections::Section;
use crate::sections::settings::JsonValue;

mod tests;

const ENABLE_MCP_REGISTRY_PATH: &str = "general_settings.enable_mcp_registry";

#[derive(Debug, Default, Deserialize)]
pub struct Raw {
    #[serde(default)]
    general_settings: RawGeneral,
}

#[derive(Debug, Default, Deserialize)]
struct RawGeneral {
    #[serde(default)]
    enable_mcp_registry: JsonValue,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Settings {
    pub enabled: bool,
}

// GeneralSettings declares enable_mcp_registry as a boolean, so an explicit non-boolean value is a load error
impl Section for Raw {
    type Settings = Settings;

    fn convert<L>(self, _lookup: &L) -> Result<Settings, ConfigError>
    where
        L: EnvironmentLookup,
    {
        let raw = self.general_settings.enable_mcp_registry;
        match raw {
            JsonValue::Null => Ok(Settings { enabled: false }),
            JsonValue::Bool(enabled) => Ok(Settings { enabled }),
            JsonValue::String(_)
            | JsonValue::Number(_)
            | JsonValue::Array(_)
            | JsonValue::Object(_) => Err(ConfigError::InvalidScalar {
                path: ENABLE_MCP_REGISTRY_PATH.to_owned(),
                value: false,
            }),
        }
    }
}
