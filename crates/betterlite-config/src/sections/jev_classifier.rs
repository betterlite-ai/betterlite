use secrecy::SecretString;
use serde::Deserialize;

use self::resolve::router_config;
use crate::loader::{ConfigError, EnvironmentLookup};
use crate::raw::RawNumber;
use crate::sections::Section;

mod resolve;
mod tests;

const PATH_ROOT: &str = "litellm_params.complexity_router_config";

// JevClassifierConfig's declaration defaults
pub const DEFAULT_MODEL: &str = "jev-latest";
pub const DEFAULT_TIMEOUT_MS: i64 = 3000;
pub const DEFAULT_BREAKER_ENABLED: bool = true;
pub const DEFAULT_COOLDOWN_SECONDS: f64 = 30.0;

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct Raw {
    model_list: Vec<RawDeployment>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct RawDeployment {
    litellm_params: RawParams,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct RawParams {
    complexity_router_config: Option<RawRouterConfig>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct RawRouterConfig {
    classifier_type: Option<String>,
    jev_classifier_config: Option<RawJevConfig>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct RawJevConfig {
    deployment_name: Option<String>,
    model: Option<String>,
    api_key: Option<SecretString>,
    api_base: Option<String>,
    timeout_ms: Option<RawNumber>,
    instructions: Option<String>,
    circuit_breaker_enabled: Option<RawFlag>,
    #[serde(rename = "circuit_breaker_cooldown_seconds")]
    cooldown_seconds: Option<RawNumber>,
}

// a bool arrives as a literal or an os.environ reference the proxy resolves before pydantic reads it
#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum RawFlag {
    Literal(bool),
    Text(String),
}

// JevClassifierConfig: one router's TypeSafe verdict settings, already resolved from the environment
#[derive(Debug, Clone)]
pub struct Config {
    pub deployment_name: Option<String>,
    pub model: String,
    pub api_key: Option<SecretString>,
    pub api_base: Option<String>,
    pub timeout_ms: i64,
    pub instructions: Option<String>,
    pub circuit_breaker_enabled: bool,
    pub cooldown_seconds: f64,
}

// index-aligned with model_list, plus the process-wide TypeSafe environment values read once here
#[derive(Debug, Clone, Default)]
pub struct Settings {
    pub deployments: Vec<Option<Config>>,
    pub typesafe_api_key: Option<SecretString>,
    pub typesafe_api_base: Option<String>,
}

impl Section for Raw {
    type Settings = Settings;

    fn convert<L>(self, lookup: &L) -> Result<Self::Settings, ConfigError>
    where
        L: EnvironmentLookup,
    {
        // an empty environment value counts as unset, as every os.environ reference does
        let typesafe_api_key = lookup
            .lookup("TYPESAFE_API_KEY")
            .filter(|value| !value.is_empty())
            .map(SecretString::from);
        let typesafe_api_base = lookup
            .lookup("TYPESAFE_API_BASE")
            .filter(|value| !value.is_empty());
        let mut deployments = Vec::with_capacity(self.model_list.len());
        for (index, deployment) in self.model_list.into_iter().enumerate() {
            deployments.push(
                deployment
                    .litellm_params
                    .complexity_router_config
                    .map(|raw| router_config(raw, index, lookup))
                    .transpose()?
                    .flatten(),
            );
        }
        Ok(Settings {
            deployments,
            typesafe_api_key,
            typesafe_api_base,
        })
    }
}
