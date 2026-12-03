use crate::loader::{ConfigError, EnvironmentLookup};
use crate::sections::Section;
use serde::Deserialize;
mod tests;

#[derive(Debug, Default, Deserialize)]
pub struct Raw {
    #[serde(default)]
    general_settings: RawGeneral,
}
#[derive(Debug, Default, Deserialize)]
struct RawGeneral {
    require_key_mcp_access_defined: Option<bool>,
    // ast-grep-ignore: no-long-names - the general_settings wire key
    require_end_user_mcp_access_defined: Option<bool>,
}
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Settings {
    pub require_key_mcp_access_defined: bool,
    // ast-grep-ignore: no-long-names - B4672 shares this setting's wire name
    pub require_end_user_mcp_access_defined: bool,
}
impl Section for Raw {
    type Settings = Settings;
    fn convert<L: EnvironmentLookup>(self, _lookup: &L) -> Result<Settings, ConfigError> {
        Ok(Settings {
            require_key_mcp_access_defined: self
                .general_settings
                .require_key_mcp_access_defined
                .unwrap_or_default(),
            require_end_user_mcp_access_defined: self
                .general_settings
                .require_end_user_mcp_access_defined
                .unwrap_or_default(),
        })
    }
}
