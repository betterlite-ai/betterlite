use crate::loader::{ConfigError, EnvironmentLookup};
use crate::resolve::resolve_string;
use crate::sections::Section;
use crate::sections::key_management_settings::Boolean;
use serde::Deserialize;

#[derive(Debug, Default, Deserialize)]
pub struct Raw {
    #[serde(default)]
    general_settings: General,
}
#[derive(Debug, Default, Deserialize)]
struct General {
    enforce_rbac: Option<Boolean>,
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Settings {
    pub enforce_rbac: bool,
}
impl Section for Raw {
    type Settings = Settings;
    fn convert<L>(self, lookup: &L) -> Result<Settings, ConfigError>
    where
        L: EnvironmentLookup,
    {
        let enforce_rbac = match self.general_settings.enforce_rbac {
            None => false,
            Some(Boolean::Literal(value)) => value,
            Some(Boolean::Environment(text)) => {
                let resolved = resolve_string(text, "general_settings.enforce_rbac", lookup)?;
                betterlite_env::flag("general_settings.enforce_rbac", &resolved)?.unwrap_or(false)
            }
        };
        Ok(Settings { enforce_rbac })
    }
}
mod tests;
