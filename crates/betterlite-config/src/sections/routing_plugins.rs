use std::time::Duration;

use serde::Deserialize;

use crate::loader::{ConfigError, EnvironmentLookup};
use crate::raw::RawNumber;
use crate::resolve::resolve_number;
use crate::sections::Section;

mod tests;

// ComplexityRouterConfig.classifier_plugin_timeout_ms's declaration default
pub const DEFAULT_CLASSIFIER_TIMEOUT_MS: u64 = 3000;

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct Raw {
    router_settings: RawRouter,
    model_list: Vec<RawDeployment>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct RawRouter {
    plugins: Option<Vec<String>>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct RawDeployment {
    litellm_params: RawParams,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct RawParams {
    complexity_router_config: Option<RawComplexity>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct RawComplexity {
    plugins: Option<Vec<String>>,
    classifier_plugin: Option<String>,
    classifier_plugin_timeout_ms: Option<RawNumber>,
}

// The dotted plugin paths startup resolves; LiteLLM treats an absent, null and empty list alike.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Settings {
    pub router_plugins: Vec<String>,
    // index-aligned with model_list; None when the deployment has no complexity_router_config
    pub deployments: Vec<Option<ComplexityPlugins>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ComplexityPlugins {
    pub plugins: Vec<String>,
    pub classifier_plugin: Option<String>,
    pub classifier_timeout: Duration,
}

impl Section for Raw {
    type Settings = Settings;

    fn convert<L>(self, lookup: &L) -> Result<Settings, ConfigError>
    where
        L: EnvironmentLookup,
    {
        let mut deployments = Vec::with_capacity(self.model_list.len());
        for (index, deployment) in self.model_list.into_iter().enumerate() {
            let complexity = deployment.litellm_params.complexity_router_config;
            deployments.push(
                complexity
                    .map(|raw| complexity_plugins(raw, index, lookup))
                    .transpose()?,
            );
        }
        Ok(Settings {
            router_plugins: self.router_settings.plugins.unwrap_or_default(),
            deployments,
        })
    }
}

fn complexity_plugins<L>(
    raw: RawComplexity,
    index: usize,
    lookup: &L,
) -> Result<ComplexityPlugins, ConfigError>
where
    L: EnvironmentLookup,
{
    let path = format!(
        "model_list.{index}.litellm_params.complexity_router_config.classifier_plugin_timeout_ms"
    );
    let declared = resolve_number(
        raw.classifier_plugin_timeout_ms,
        &path,
        lookup,
        |text, at| {
            text.parse::<u64>()
                .map_err(|source| ConfigError::InvalidInteger {
                    path: at.to_owned(),
                    source,
                })
        },
    )?;
    let millis = declared.unwrap_or(DEFAULT_CLASSIFIER_TIMEOUT_MS);
    // the declaration says gt=0, so a zero budget is refused instead of timing out at once
    if millis == 0 {
        return Err(ConfigError::InvalidScalar { path, value: false });
    }
    Ok(ComplexityPlugins {
        plugins: raw.plugins.unwrap_or_default(),
        classifier_plugin: raw.classifier_plugin,
        classifier_timeout: Duration::from_millis(millis),
    })
}
