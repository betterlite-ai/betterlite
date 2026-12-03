use crate::loader::{ConfigError, EnvironmentLookup};
use crate::sections::Section;
use serde::Deserialize;
mod tests;

#[derive(Debug, Default, Deserialize)]
pub struct Raw {
    #[serde(default)]
    general_settings: General,
}
#[derive(Debug, Default, Deserialize)]
struct General {
    #[serde(rename = "mcp_allow_all_keys_respects_mcp_scope")]
    respects_scope: Option<Flag>,
}
#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum Flag {
    Literal(bool),
    Reference(String),
}
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Settings {
    pub respects_scope: bool,
}
impl Section for Raw {
    type Settings = Settings;
    fn convert<L>(self, lookup: &L) -> Result<Settings, ConfigError>
    where
        L: EnvironmentLookup,
    {
        let respects_scope = match self
            .general_settings
            .respects_scope
            .unwrap_or(Flag::Literal(false))
        {
            Flag::Literal(enabled) => enabled,
            Flag::Reference(reference) => {
                let variable = reference.strip_prefix("os.environ/").ok_or_else(|| {
                    ConfigError::InvalidScalar {
                        path: "general_settings.mcp_allow_all_keys_respects_mcp_scope".to_owned(),
                        value: false,
                    }
                })?;
                let text = lookup.lookup(variable).unwrap_or_default();
                betterlite_env::flag(variable, &text)?.unwrap_or(false)
            }
        };
        Ok(Settings { respects_scope })
    }
}
