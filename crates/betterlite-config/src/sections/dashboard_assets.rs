use betterlite_env::flag;
use serde::Deserialize;

use crate::loader::{ConfigError, EnvironmentLookup};
use crate::sections::Section;

mod tests;

#[derive(Debug, Default, Deserialize)]
pub struct Raw {
    #[serde(skip)]
    _no_yaml_keys: (),
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Settings {
    pub non_root: bool,
    pub ui_path: Option<String>,
    pub assets_path: Option<String>,
}

impl Section for Raw {
    type Settings = Settings;

    fn convert<L>(self, lookup: &L) -> Result<Settings, ConfigError>
    where
        L: EnvironmentLookup,
    {
        let non_root = lookup.lookup("LITELLM_NON_ROOT").unwrap_or_default();
        Ok(Settings {
            non_root: flag("LITELLM_NON_ROOT", &non_root)?.unwrap_or(false),
            ui_path: lookup.lookup("LITELLM_UI_PATH"),
            assets_path: lookup.lookup("LITELLM_ASSETS_PATH"),
        })
    }
}
