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
    require_key_mcp_access_defined: Option<Flag>,
    #[serde(rename = "require_end_user_mcp_access_defined")]
    end_user_required: Option<Flag>,
}
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Settings {
    pub require_key_mcp_access_defined: bool,
    // ast-grep-ignore: no-long-names - B4672 shares this setting's wire name
    pub require_end_user_mcp_access_defined: bool,
}
impl Section for Raw {
    type Settings = Settings;
    fn convert<L>(self, lookup: &L) -> Result<Settings, ConfigError>
    where
        L: EnvironmentLookup,
    {
        Ok(Settings {
            require_key_mcp_access_defined: flag(
                self.general_settings.require_key_mcp_access_defined,
                "general_settings.require_key_mcp_access_defined",
                lookup,
            )?,
            // ast-grep-ignore: no-long-names - the task requires this public setting name
            require_end_user_mcp_access_defined: flag(
                self.general_settings.end_user_required,
                "general_settings.require_end_user_mcp_access_defined",
                lookup,
            )?,
        })
    }
}
#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum Flag {
    Literal(bool),
    Reference(String),
}
fn flag<L>(value: Option<Flag>, path: &str, lookup: &L) -> Result<bool, ConfigError>
where
    L: EnvironmentLookup,
{
    match value {
        None => Ok(false),
        Some(Flag::Literal(enabled)) => Ok(enabled),
        Some(Flag::Reference(reference)) => {
            let invalid = || ConfigError::InvalidScalar {
                path: path.to_owned(),
                value: false,
            };
            let variable = reference.strip_prefix("os.environ/").ok_or_else(invalid)?;
            let Some(text) = lookup.lookup(variable).filter(|text| !text.is_empty()) else {
                return Ok(false);
            };
            Ok(betterlite_env::flag(variable, &text)?.unwrap_or(false))
        }
    }
}
