use std::collections::BTreeMap;
use std::fmt;

use betterlite_models::decisions::Json;
use betterlite_secret_managers::secret_lookup::{SecretLookup, SecretValue};
use secrecy::ExposeSecret as _;
use serde::Deserialize;

use crate::loader::{ConfigError, EnvironmentLookup};
use crate::ptu_pricing::{PTU_COST_ATTRIBUTION_ENV_VAR, load_ptu_cost_flag};
use crate::sections::Section;

pub const LITELLM_ENVIRONMENT_ENV_VAR: &str = "LITELLM_ENVIRONMENT";

const REFERENCE_PREFIX: &str = "os.environ/";

mod tests;

#[derive(Debug, Default, Deserialize)]
pub struct Raw {
    #[serde(default)]
    model_list: Vec<RawDeployment>,
}

#[derive(Debug, Default, Deserialize)]
struct RawDeployment {
    #[serde(default)]
    model_info: DeferredInfo,
}

// The PTU and team model_info fields as written: the router validates them, and a reference resolves once the manager exists.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct DeferredInfo {
    ptu_count: Option<Json>,
    cost_per_ptu_per_hour: Option<Json>,
    ptu_effective_from: Option<Json>,
    ptu_effective_to: Option<Json>,
    db_model: Option<Json>,
    team_id: Option<Json>,
    team_public_model_name: Option<Json>,
}

// The router reads the PTU flag and resolves model_info references when it is built, so convert reads no lookup.
#[derive(Clone, Default)]
pub struct Settings {
    pub environment: Option<String>,
    pub flag_environment: BTreeMap<String, String>,
    pub deployments: Vec<DeferredInfo>,
    pub reference_environment: BTreeMap<String, String>,
}

// A referenced variable can hold a token, so Debug names the captured variables and never their values.
impl fmt::Debug for Settings {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let names: Vec<&String> = self.reference_environment.keys().collect();
        f.debug_struct("Settings")
            .field("environment", &self.environment)
            .field("flag_environment", &self.flag_environment)
            .field("deployments", &self.deployments)
            .field("reference_names", &names)
            .finish_non_exhaustive()
    }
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

impl DeferredInfo {
    fn fields(&self) -> [(&'static str, Option<&Json>); 7] {
        [
            ("ptu_count", self.ptu_count.as_ref()),
            ("cost_per_ptu_per_hour", self.cost_per_ptu_per_hour.as_ref()),
            ("ptu_effective_from", self.ptu_effective_from.as_ref()),
            ("ptu_effective_to", self.ptu_effective_to.as_ref()),
            ("db_model", self.db_model.as_ref()),
            ("team_id", self.team_id.as_ref()),
            (
                "team_public_model_name",
                self.team_public_model_name.as_ref(),
            ),
        ]
    }

    // Each declared field with its references read through the manager, then the process environment; an unresolved one is null.
    #[must_use]
    pub fn resolve(
        &self,
        secrets: &SecretLookup,
        environment: &BTreeMap<String, String>,
    ) -> Vec<(&'static str, Json)> {
        let mut resolved = Vec::new();
        for (name, declared) in self.fields() {
            let value = match declared {
                None => continue,
                Some(Json::Text(text)) if text.starts_with(REFERENCE_PREFIX) => {
                    match secrets.get_secret(environment, text, None) {
                        Ok(Some(SecretValue::Text(secret))) => {
                            Json::Text(secret.expose_secret().to_owned())
                        }
                        Ok(Some(SecretValue::Bool(flag))) => Json::Bool(flag),
                        Ok(None) | Err(_) => Json::Null,
                    }
                }
                Some(value) => value.clone(),
            };
            resolved.push((name, value));
        }
        resolved
    }
}

impl Section for Raw {
    type Settings = Settings;

    fn convert<L>(self, lookup: &L) -> Result<Settings, ConfigError>
    where
        L: EnvironmentLookup,
    {
        // Only the names the router reads go into these maps, since the loader's lookup answers one name at a time.
        let mut environment = BTreeMap::new();
        for name in [LITELLM_ENVIRONMENT_ENV_VAR, PTU_COST_ATTRIBUTION_ENV_VAR] {
            if let Some(value) = lookup.lookup(name) {
                environment.insert(name.to_owned(), value);
            }
        }
        let deployments: Vec<DeferredInfo> = self
            .model_list
            .into_iter()
            .map(|deployment| deployment.model_info)
            .collect();
        let mut references = BTreeMap::new();
        for info in &deployments {
            for (_, declared) in info.fields() {
                let Some(Json::Text(text)) = declared else {
                    continue;
                };
                let Some(name) = text.strip_prefix(REFERENCE_PREFIX) else {
                    continue;
                };
                // oidc/env/NAME and oidc/env_path/NAME read NAME itself
                let audience = name
                    .strip_prefix("oidc/env/")
                    .or_else(|| name.strip_prefix("oidc/env_path/"));
                for read in [Some(name), audience].into_iter().flatten() {
                    if let Some(value) = lookup.lookup(read) {
                        references.insert(read.to_owned(), value);
                    }
                }
            }
        }
        Ok(Settings {
            environment: lookup.lookup(LITELLM_ENVIRONMENT_ENV_VAR),
            flag_environment: environment,
            deployments,
            reference_environment: references,
        })
    }
}
