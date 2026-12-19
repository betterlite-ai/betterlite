use std::collections::BTreeMap;

use serde::{Deserialize, de::IgnoredAny};

use crate::loader::{ConfigError, EnvironmentLookup};
use crate::ptu_pricing::PTU_COST_ATTRIBUTION_ENV_VAR;
use crate::sections::Section;

pub const LITELLM_ENVIRONMENT_ENV_VAR: &str = "LITELLM_ENVIRONMENT";

mod tests;

// env-only section: every key is reported to the loader, and the box keeps the map value non-zero-sized for clippy
#[derive(Debug, Default, Deserialize)]
#[serde(transparent)]
pub struct Raw(pub BTreeMap<String, Box<IgnoredAny>>);

#[derive(Debug, Clone, Default)]
pub struct Settings {
    pub environment: Option<String>,
    pub flag_environment: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Default)]
pub struct RouterConstruction {
    pub environment: Option<String>,
    pub ptu_cost_attribution: bool,
}

impl Section for Raw {
    type Settings = Settings;

    fn convert<L>(self, lookup: &L) -> Result<Settings, ConfigError>
    where
        L: EnvironmentLookup,
    {
        // Only the names the flag reads go into its map, since the loader's lookup answers one name at a time.
        let mut flag_environment = BTreeMap::new();
        for name in [LITELLM_ENVIRONMENT_ENV_VAR, PTU_COST_ATTRIBUTION_ENV_VAR] {
            if let Some(value) = lookup.lookup(name) {
                flag_environment.insert(name.to_owned(), value);
            }
        }
        let environment = flag_environment.get(LITELLM_ENVIRONMENT_ENV_VAR).cloned();
        Ok(Settings {
            environment,
            flag_environment,
        })
    }
}
