use std::collections::BTreeMap;

use betterlite_secret_managers::secret_lookup::SecretLookup;
use serde::{Deserialize, de::IgnoredAny};

use crate::loader::{ConfigError, EnvironmentLookup};
use crate::ptu_pricing::load_ptu_cost_flag;
use crate::sections::Section;

pub const LITELLM_ENVIRONMENT_ENV_VAR: &str = "LITELLM_ENVIRONMENT";

mod tests;

// env-only section: every key is reported to the loader, and the box keeps the map value non-zero-sized for clippy
#[derive(Debug, Default, Deserialize)]
#[serde(transparent)]
pub struct Raw(pub BTreeMap<String, Box<IgnoredAny>>);

// The router reads the PTU flag when it is built, after the secret manager exists, so convert reads no lookup.
#[derive(Debug, Clone, Default)]
pub struct Settings {
    pub environment: Option<String>,
}

// What Router(...) reads while it registers deployments: the LITELLM_ENVIRONMENT name and the PTU attribution flag.
#[derive(Debug, Clone, Default)]
pub struct RouterConstruction {
    pub environment: Option<String>,
    pub ptu_cost_attribution: bool,
}

impl RouterConstruction {
    // Router(...) reads both after get_config selected the manager and applied environment_variables.
    #[must_use]
    pub fn read(secrets: &SecretLookup, environment: &BTreeMap<String, String>) -> Self {
        Self {
            environment: environment.get(LITELLM_ENVIRONMENT_ENV_VAR).cloned(),
            ptu_cost_attribution: load_ptu_cost_flag(secrets, environment),
        }
    }
}

impl Section for Raw {
    type Settings = Settings;

    fn convert<L>(self, lookup: &L) -> Result<Settings, ConfigError>
    where
        L: EnvironmentLookup,
    {
        Ok(Settings {
            environment: lookup.lookup(LITELLM_ENVIRONMENT_ENV_VAR),
        })
    }
}
