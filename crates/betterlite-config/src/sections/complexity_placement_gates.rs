use serde::Deserialize;

use crate::loader::{ConfigError, EnvironmentLookup};
use crate::resolve::resolve_string;
use crate::sections::Section;

mod tests;

const PATH_ROOT: &str = "litellm_params.complexity_router_config";
const MODALITY_ROUTING_KEY: &str = "modality_routing";
const MODALITY_PIN_OVERRIDE_KEY: &str = "modality_pin_override";
const ENV_MARKER: &str = "os.environ/";

// ComplexityRouterConfig's declaration defaults for the modality gate
pub const DEFAULT_MODALITY_ROUTING: bool = false;
pub const DEFAULT_MODALITY_PIN_OVERRIDE: bool = false;

#[derive(Debug, Default, Deserialize)]
pub struct Raw {
    #[serde(default)]
    model_list: Vec<RawDeployment>,
}

#[derive(Debug, Default, Deserialize)]
struct RawDeployment {
    #[serde(default)]
    litellm_params: RawParams,
}

#[derive(Debug, Default, Deserialize)]
struct RawParams {
    #[serde(default)]
    complexity_router_config: Option<RawRouterConfig>,
}

#[derive(Debug, Default, Deserialize)]
struct RawRouterConfig {
    #[serde(default)]
    modality_routing: Option<RawFlag>,
    #[serde(default)]
    modality_pin_override: Option<RawFlag>,
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum RawFlag {
    Literal(bool),
    Text(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Config {
    pub modality_routing: bool,
    pub modality_pin_override: bool,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            modality_routing: DEFAULT_MODALITY_ROUTING,
            modality_pin_override: DEFAULT_MODALITY_PIN_OVERRIDE,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Settings {
    // index-aligned with model_list; None when the deployment configures neither key
    pub deployments: Vec<Option<Config>>,
}

impl Section for Raw {
    type Settings = Settings;

    fn convert<L>(self, lookup: &L) -> Result<Self::Settings, ConfigError>
    where
        L: EnvironmentLookup,
    {
        let mut deployments = Vec::with_capacity(self.model_list.len());
        for (index, deployment) in self.model_list.into_iter().enumerate() {
            deployments.push(
                deployment
                    .litellm_params
                    .complexity_router_config
                    .map(|raw| raw.resolve(index, lookup))
                    .transpose()?,
            );
        }
        Ok(Settings { deployments })
    }
}

impl RawRouterConfig {
    fn resolve<L>(self, index: usize, lookup: &L) -> Result<Config, ConfigError>
    where
        L: EnvironmentLookup,
    {
        let prefix = format!("model_list.{index}.{PATH_ROOT}");
        Ok(Config {
            modality_routing: flag(
                self.modality_routing,
                &format!("{prefix}.{MODALITY_ROUTING_KEY}"),
                lookup,
                DEFAULT_MODALITY_ROUTING,
            )?,
            modality_pin_override: flag(
                self.modality_pin_override,
                &format!("{prefix}.{MODALITY_PIN_OVERRIDE_KEY}"),
                lookup,
                DEFAULT_MODALITY_PIN_OVERRIDE,
            )?,
        })
    }
}

// an os.environ/ reference resolves once here, and an empty variable counts as unset
fn flag<L>(
    declared: Option<RawFlag>,
    path: &str,
    lookup: &L,
    default: bool,
) -> Result<bool, ConfigError>
where
    L: EnvironmentLookup,
{
    let Some(raw) = declared else {
        return Ok(default);
    };
    match raw {
        RawFlag::Literal(found) => Ok(found),
        RawFlag::Text(text) => {
            let name = text.strip_prefix(ENV_MARKER).unwrap_or(path).to_owned();
            let resolved = resolve_string(text, path, lookup)?;
            Ok(betterlite_env::flag(&name, &resolved)?.unwrap_or(default))
        }
    }
}
