mod tests;

pub mod deployment;

use std::collections::BTreeSet;
use std::time::Duration;

use serde::Deserialize;

use self::deployment::{Deployment, RawDeployment, RawValue, read};
use crate::loader::{ConfigError, EnvironmentLookup};
use crate::sections::Section;

const MAX_TOKENS_VARIABLE: &str = "BACKGROUND_HEALTH_CHECK_MAX_TOKENS";
const MAX_TOKENS_REASONING_VARIABLE: &str = "BACKGROUND_HEALTH_CHECK_MAX_TOKENS_REASONING";
const TIMEOUT_VARIABLE: &str = "HEALTH_CHECK_TIMEOUT_SECONDS";
const PROMPT_VARIABLE: &str = "DEFAULT_HEALTH_CHECK_PROMPT";
const DEFAULT_PROMPT: &str = "test from litellm";
const DEFAULT_TIMEOUT: Duration = Duration::from_secs(60);
const GENERAL_SETTINGS: &str = "general_settings";
const SKIP_DISABLED_KEY: &str = "health_check_skip_disabled_background_models";
const MODEL_GROUPS_KEY: &str = "background_health_check_model_groups";

#[derive(Debug, Default, Deserialize)]
pub struct Raw {
    #[serde(default)]
    general_settings: RawGeneral,
    #[serde(default)]
    model_list: Vec<RawDeployment>,
}

#[derive(Debug, Default, Deserialize)]
struct RawGeneral {
    #[serde(default, rename = "health_check_skip_disabled_background_models")]
    skip_disabled_models: Option<RawValue<bool>>,
    #[serde(default, rename = "background_health_check_model_groups")]
    model_groups: Option<RawValue<Vec<String>>>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Settings {
    pub skip_disabled_models: bool,
    pub model_groups: Option<BTreeSet<String>>,
    pub max_tokens: Option<i64>,
    pub max_tokens_reasoning: Option<i64>,
    pub timeout: Duration,
    pub prompt: String,
    // index-aligned with model_list: the loader converts every entry in file order
    pub deployments: Vec<Deployment>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            skip_disabled_models: false,
            model_groups: None,
            max_tokens: None,
            max_tokens_reasoning: None,
            timeout: DEFAULT_TIMEOUT,
            prompt: DEFAULT_PROMPT.to_owned(),
            deployments: Vec::new(),
        }
    }
}

impl Section for Raw {
    type Settings = Settings;

    fn convert<L>(self, lookup: &L) -> Result<Self::Settings, ConfigError>
    where
        L: EnvironmentLookup,
    {
        let RawGeneral {
            skip_disabled_models: configured_skip_disabled,
            model_groups: configured_model_groups,
        } = self.general_settings;
        let skip_disabled_models = read(
            configured_skip_disabled,
            GENERAL_SETTINGS,
            SKIP_DISABLED_KEY,
        )?
        .unwrap_or(false);
        let model_groups = read(configured_model_groups, GENERAL_SETTINGS, MODEL_GROUPS_KEY)?
            .map(|groups| groups.into_iter().collect::<BTreeSet<String>>());
        let configured_timeout = betterlite_env::number::<i64>(
            TIMEOUT_VARIABLE,
            &lookup.lookup(TIMEOUT_VARIABLE).unwrap_or_default(),
        )?;
        // asyncio.wait_for takes a negative timeout and times every probe out at once
        let timeout = configured_timeout.map_or(DEFAULT_TIMEOUT, |seconds| {
            Duration::from_secs(u64::try_from(seconds).unwrap_or_default())
        });
        let prompt = lookup
            .lookup(PROMPT_VARIABLE)
            .unwrap_or_else(|| DEFAULT_PROMPT.to_owned());
        let mut deployments = Vec::with_capacity(self.model_list.len());
        for (index, deployment) in self.model_list.into_iter().enumerate() {
            deployments.push(deployment.convert(index)?);
        }
        Ok(Settings {
            skip_disabled_models,
            model_groups,
            // LiteLLM's import-time try/except turns a malformed token variable into unset
            max_tokens: token_limit(lookup, MAX_TOKENS_VARIABLE),
            max_tokens_reasoning: token_limit(lookup, MAX_TOKENS_REASONING_VARIABLE),
            timeout,
            prompt,
            deployments,
        })
    }
}

fn token_limit<L>(lookup: &L, variable: &str) -> Option<i64>
where
    L: EnvironmentLookup,
{
    betterlite_env::number::<i64>(variable, &lookup.lookup(variable).unwrap_or_default())
        .ok()
        .flatten()
}
