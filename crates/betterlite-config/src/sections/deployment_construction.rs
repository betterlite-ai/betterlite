use std::collections::BTreeMap;

use betterlite_secret_managers::secret_lookup::SecretLookup;
use serde::{Deserialize, de::IgnoredAny};

use crate::loader::{ConfigError, EnvironmentLookup};
use crate::ptu_pricing::{PTU_COST_ATTRIBUTION_ENV_VAR, load_ptu_cost_flag};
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
    pub ptu_cost_attribution: bool,
}

impl Section for Raw {
    type Settings = Settings;

    fn convert<L>(self, lookup: &L) -> Result<Settings, ConfigError>
    where
        L: EnvironmentLookup,
    {
        // Only the names the flag reads go into its map, since the loader's lookup answers one name at a time.
        let mut environment = BTreeMap::new();
        for name in [LITELLM_ENVIRONMENT_ENV_VAR, PTU_COST_ATTRIBUTION_ENV_VAR] {
            if let Some(value) = lookup.lookup(name) {
                environment.insert(name.to_owned(), value);
            }
        }
        Ok(Settings {
            environment: lookup.lookup(LITELLM_ENVIRONMENT_ENV_VAR),
            ptu_cost_attribution: load_ptu_cost_flag(
                &SecretLookup::environment_only(),
                &environment,
            ),
        })
    }
}
