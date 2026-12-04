use serde::Deserialize;
use serde::de::IgnoredAny;

use crate::loader::{ConfigError, EnvironmentLookup};
use crate::sections::Section;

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
    enable_mcp_registry: Option<RawFlag>,
}

// GeneralSettings declares enable_mcp_registry as a boolean, so every other value is kept out of the field
#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum RawFlag {
    Bool(bool),
    Other(IgnoredAny),
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Settings {
    pub enabled: bool,
}

// An absent or null value is the default; an explicit non-boolean value is a load error
impl Section for Raw {
    type Settings = Settings;

    fn convert<L>(self, _lookup: &L) -> Result<Settings, ConfigError>
    where
        L: EnvironmentLookup,
    {
        match self.general_settings.enable_mcp_registry {
            None => Ok(Settings { enabled: false }),
            Some(RawFlag::Bool(enabled)) => Ok(Settings { enabled }),
            Some(RawFlag::Other(_)) => Err(ConfigError::InvalidScalar {
                path: ENABLE_MCP_REGISTRY_PATH.to_owned(),
                value: false,
            }),
        }
    }
}
