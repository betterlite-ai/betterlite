use serde::Deserialize;

use crate::loader::{ConfigError, EnvironmentLookup};
use crate::raw::RawNumber;
use crate::resolve::{parse_integer, resolve_number, resolve_string};
use crate::sections::Section;
use crate::sections::settings::JsonValue;

mod tests;

const PATH_ROOT: &str = "litellm_params.complexity_router_config";
const CLASSIFICATION_MODE_KEY: &str = "classification_mode";
const SESSION_AFFINITY_KEY: &str = "session_affinity";
const DEPLOYMENT_AFFINITY_KEY: &str = "deployment_affinity";
const SESSION_AFFINITY_TTL_KEY: &str = "session_affinity_ttl_seconds";
const ENV_MARKER: &str = "os.environ/";

// ComplexityRouterConfig's declaration defaults for the keys this section reads
pub const DEFAULT_SESSION_AFFINITY: bool = false;
pub const DEFAULT_DEPLOYMENT_AFFINITY: bool = true;
pub const DEFAULT_SESSION_AFFINITY_TTL: u32 = 3600;
pub const MIN_SESSION_AFFINITY_TTL: u32 = 1;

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
    classification_mode: Option<String>,
    #[serde(default)]
    session_affinity: Option<RawFlag>,
    #[serde(default)]
    deployment_affinity: Option<RawFlag>,
    #[serde(default)]
    session_affinity_ttl_seconds: Option<RawNumber>,
    #[serde(default)]
    plugins: Option<Vec<JsonValue>>,
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum RawFlag {
    Literal(bool),
    Text(String),
}

// ComplexityRouterConfig.classification_mode's declared values
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ClassificationMode {
    #[default]
    EveryRequest,
    UserTurn,
}

impl ClassificationMode {
    fn parse(text: &str) -> Option<Self> {
        match text {
            "every_request" => Some(Self::EveryRequest),
            "user_turn" => Some(Self::UserTurn),
            _ => None,
        }
    }
}

// the plugin list replaces the pin machinery; the newtype keeps clippy's struct_excessive_bools off Config
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PluginsFlag(pub bool);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Config {
    pub classification_mode: ClassificationMode,
    pub session_affinity: bool,
    pub deployment_affinity: bool,
    pub session_affinity_ttl_seconds: u32,
    pub plugins_configured: PluginsFlag,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            classification_mode: ClassificationMode::default(),
            session_affinity: DEFAULT_SESSION_AFFINITY,
            deployment_affinity: DEFAULT_DEPLOYMENT_AFFINITY,
            session_affinity_ttl_seconds: DEFAULT_SESSION_AFFINITY_TTL,
            plugins_configured: PluginsFlag(false),
        }
    }
}

impl Config {
    // ComplexityRouter._uses_tier_pin: the pin machinery runs unless routing plugins replace it
    #[must_use]
    pub const fn uses_tier_pin(&self) -> bool {
        (self.session_affinity || matches!(self.classification_mode, ClassificationMode::UserTurn))
            && !self.plugins_configured.0
    }

    // ComplexityRouter._uses_deployment_pin: the tier pin implies the deployment pin
    #[must_use]
    pub const fn uses_deployment_pin(&self) -> bool {
        if self.uses_tier_pin() {
            return true;
        }
        self.deployment_affinity && !self.plugins_configured.0
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Settings {
    // index-aligned with model_list; None when the deployment configures none of the five keys
    pub deployments: Vec<Option<Config>>,
}

impl Settings {
    // the settings of the model_list row at index, or the declaration defaults when it configures none
    #[must_use]
    pub fn deployment(&self, index: usize) -> Option<&Config> {
        self.deployments.get(index)?.as_ref()
    }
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
            classification_mode: mode(
                self.classification_mode,
                &format!("{prefix}.{CLASSIFICATION_MODE_KEY}"),
                lookup,
            )?,
            session_affinity: flag(
                self.session_affinity,
                &format!("{prefix}.{SESSION_AFFINITY_KEY}"),
                lookup,
                DEFAULT_SESSION_AFFINITY,
            )?,
            deployment_affinity: flag(
                self.deployment_affinity,
                &format!("{prefix}.{DEPLOYMENT_AFFINITY_KEY}"),
                lookup,
                DEFAULT_DEPLOYMENT_AFFINITY,
            )?,
            session_affinity_ttl_seconds: ttl(
                self.session_affinity_ttl_seconds,
                &format!("{prefix}.{SESSION_AFFINITY_TTL_KEY}"),
                lookup,
            )?,
            // LiteLLM reads a configured plugin list by truthiness
            plugins_configured: PluginsFlag(self.plugins.is_some_and(|list| !list.is_empty())),
        })
    }
}

// an os.environ/ reference resolves once here, and an empty variable counts as unset
fn mode<L>(
    declared: Option<String>,
    path: &str,
    lookup: &L,
) -> Result<ClassificationMode, ConfigError>
where
    L: EnvironmentLookup,
{
    let Some(text) = declared else {
        return Ok(ClassificationMode::default());
    };
    let is_reference = text.starts_with(ENV_MARKER);
    let resolved = resolve_string(text, path, lookup)?;
    if is_reference && resolved.is_empty() {
        return Ok(ClassificationMode::default());
    }
    ClassificationMode::parse(&resolved).ok_or_else(|| invalid(path))
}

// a bool arrives as a literal or an os.environ reference the proxy resolves before pydantic reads it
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

// session_affinity_ttl_seconds is gt=0 in the declaration
fn ttl<L>(value: Option<RawNumber>, path: &str, lookup: &L) -> Result<u32, ConfigError>
where
    L: EnvironmentLookup,
{
    match resolve_number(value, path, lookup, parse_integer)? {
        None => Ok(DEFAULT_SESSION_AFFINITY_TTL),
        Some(found) if found < MIN_SESSION_AFFINITY_TTL => Err(invalid(path)),
        Some(found) => Ok(found),
    }
}

fn invalid(path: &str) -> ConfigError {
    ConfigError::InvalidScalar {
        path: path.to_owned(),
        value: false,
    }
}
