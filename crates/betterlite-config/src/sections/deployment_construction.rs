use std::collections::BTreeMap;
use std::fmt;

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

// What Router(...) reads while it registers deployments: the LITELLM_ENVIRONMENT name, the PTU attribution flag and the environment get_secret reads.
#[derive(Clone, Default)]
pub struct RouterConstruction {
    pub environment: Option<String>,
    pub ptu_cost_attribution: bool,
    // the map read was given, so the router's lookup resolves provider bases and keys over it and never over std::env
    pub variables: BTreeMap<String, String>,
}

impl RouterConstruction {
    // Router(...) reads both after get_config selected the manager and applied environment_variables.
    #[must_use]
    pub fn read(secrets: &SecretLookup, environment: &BTreeMap<String, String>) -> Self {
        Self {
            environment: environment.get(LITELLM_ENVIRONMENT_ENV_VAR).cloned(),
            ptu_cost_attribution: load_ptu_cost_flag(secrets, environment),
            variables: environment.clone(),
        }
    }
}

// The variables hold provider keys, so Debug shows the two values read from them and never the map.
impl fmt::Debug for RouterConstruction {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RouterConstruction")
            .field("environment", &self.environment)
            .field("ptu_cost_attribution", &self.ptu_cost_attribution)
            .finish_non_exhaustive()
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
