use std::collections::BTreeMap;

use betterlite_models::decisions::Json;
use serde::Deserialize;

use crate::loader::{ConfigError, EnvironmentLookup};
use crate::ptu_pricing::PTU_COST_ATTRIBUTION_ENV_VAR;
use crate::sections::Section;

pub const LITELLM_ENVIRONMENT_ENV_VAR: &str = "LITELLM_ENVIRONMENT";

mod tests;

#[derive(Debug, Default, Deserialize)]
pub struct Raw {
    #[serde(default)]
    model_list: Vec<RawDeployment>,
}

#[derive(Debug, Default, Deserialize)]
struct RawDeployment {
    #[serde(default)]
    model_info: RawInfo,
}

// The model_info keys LiteLLM's declares_ptu checks; their values stay in the document for the router.
#[derive(Debug, Default, Deserialize)]
struct RawInfo {
    ptu_count: Option<Json>,
    cost_per_ptu_per_hour: Option<Json>,
    ptu_effective_from: Option<Json>,
    ptu_effective_to: Option<Json>,
}

impl RawInfo {
    fn declares_ptu(&self) -> bool {
        self.ptu_count.is_some()
            || self.cost_per_ptu_per_hour.is_some()
            || self.ptu_effective_from.is_some()
            || self.ptu_effective_to.is_some()
    }
}

#[derive(Debug, Clone, Default)]
pub struct Settings {
    pub environment: Option<String>,
    pub flag_environment: BTreeMap<String, String>,
    pub ptu_declared: bool,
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
        let ptu_declared = self
            .model_list
            .iter()
            .any(|deployment| deployment.model_info.declares_ptu());
        Ok(Settings {
            environment,
            flag_environment,
            ptu_declared,
        })
    }
}
