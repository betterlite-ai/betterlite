use serde::Deserialize;
use serde::de::IgnoredAny;

use crate::loader::{ConfigError, EnvironmentLookup};
use crate::resolve::resolve_string;
use crate::sections::Section;

mod tests;

#[derive(Debug, Default, Deserialize)]
pub struct Raw {
    #[serde(default)]
    router_settings: RawRouter,
    #[serde(default)]
    model_list: Vec<RawDeployment>,
}

#[derive(Debug, Default, Deserialize)]
struct RawRouter {
    #[serde(default)]
    enable_pre_call_checks: Option<RawFlag>,
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum RawFlag {
    Boolean(bool),
    Text(String),
}

#[derive(Debug, Default, Deserialize)]
struct RawDeployment {
    #[serde(default)]
    litellm_params: RawParams,
}

#[derive(Debug, Default, Deserialize)]
struct RawParams {
    region_name: Option<RawText>,
}

// region_name is declared str | None, so another type is a load error that names the path.
#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum RawText {
    Text(String),
    Other(IgnoredAny),
}

// enable_pre_call_checks is the switch over the pre-call filters; it defaults off.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Settings {
    pub enable_pre_call_checks: bool,
    pub deployment_regions: Vec<Option<String>>,
}

impl Section for Raw {
    type Settings = Settings;

    fn convert<L>(self, lookup: &L) -> Result<Self::Settings, ConfigError>
    where
        L: EnvironmentLookup,
    {
        let mut deployment_regions = Vec::with_capacity(self.model_list.len());
        for (index, deployment) in self.model_list.into_iter().enumerate() {
            let path = format!("model_list.{index}.litellm_params.region_name");
            deployment_regions.push(configured_region(
                deployment.litellm_params.region_name,
                &path,
                lookup,
            )?);
        }
        Ok(Settings {
            enable_pre_call_checks: configured_flag(
                self.router_settings.enable_pre_call_checks,
                "router_settings.enable_pre_call_checks",
                lookup,
            )?,
            deployment_regions,
        })
    }
}

// ProxyConfig resolves os.environ/ strings in router_settings before Router init; the text is then read as a flag.
fn configured_flag<L>(value: Option<RawFlag>, path: &str, lookup: &L) -> Result<bool, ConfigError>
where
    L: EnvironmentLookup,
{
    match value {
        None => Ok(false),
        Some(RawFlag::Boolean(flag)) => Ok(flag),
        Some(RawFlag::Text(text)) => {
            let name = text.strip_prefix("os.environ/").unwrap_or(path).to_owned();
            let resolved = resolve_string(text, path, lookup)?;
            Ok(betterlite_env::flag(&name, &resolved)?.unwrap_or(false))
        }
    }
}

fn configured_region<L>(
    value: Option<RawText>,
    path: &str,
    lookup: &L,
) -> Result<Option<String>, ConfigError>
where
    L: EnvironmentLookup,
{
    match value {
        None => Ok(None),
        Some(RawText::Text(text)) => resolve_string(text, path, lookup).map(Some),
        Some(RawText::Other(_)) => Err(ConfigError::InvalidScalar {
            path: path.to_owned(),
            value: false,
        }),
    }
}
