use betterlite_models::model_registration::JsonObject;
use serde::Deserialize;
use serde::de::IgnoredAny;

use crate::env_integer::timeout::RequestTimeout;
use crate::loader::{ConfigError, EnvironmentLookup};
use crate::raw::RawNumber;
use crate::resolve::{parse_float, resolve_number, resolve_string};
use crate::sections::Section;

mod defaults;
mod tests;

#[derive(Debug, Default, Deserialize)]
pub struct Raw {
    #[serde(default)]
    model_list: Vec<RawDeployment>,
    #[serde(default)]
    router_settings: RawRouter,
    #[serde(default)]
    litellm_settings: RawLiteLlm,
}

#[derive(Debug, Default, Deserialize)]
struct RawDeployment {
    #[serde(default)]
    litellm_params: RawParams,
}

#[derive(Debug, Default, Deserialize)]
struct RawParams {
    timeout: Option<RawNumber>,
    stream_timeout: Option<RawNumber>,
    request_timeout: Option<RawNumber>,
}

#[derive(Debug, Default, Deserialize)]
struct RawRouter {
    timeout: Option<RawNumber>,
    stream_timeout: Option<RawNumber>,
    default_litellm_params: Option<defaults::RawDefaultMap>,
    expose_router_debug_in_errors: Option<RawFlag>,
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum RawFlag {
    Boolean(bool),
    Text(String),
    Other(IgnoredAny),
}

#[derive(Debug, Default, Deserialize)]
struct RawLiteLlm {
    request_timeout: Option<RawNumber>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct RouterTimeouts {
    pub timeout: Option<f64>,
    pub stream_timeout: Option<f64>,
    pub default_timeout: Option<f64>,
    pub default_stream_timeout: Option<f64>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct DeploymentTimeouts {
    pub timeout: Option<f64>,
    pub stream_timeout: Option<f64>,
    pub request_timeout: Option<f64>,
}

// deployments stay index-aligned with model_list, which the router keeps in config order
#[derive(Debug, Clone, PartialEq)]
pub struct Settings {
    pub global: RequestTimeout,
    pub router: RouterTimeouts,
    pub deployments: Vec<DeploymentTimeouts>,
    pub default_litellm_params: JsonObject,
    pub expose_router_debug_in_errors: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            global: RequestTimeout {
                seconds: RequestTimeout::DEFAULT_SECONDS,
                explicitly_set: false,
            },
            router: RouterTimeouts::default(),
            deployments: Vec::new(),
            default_litellm_params: JsonObject::new(),
            expose_router_debug_in_errors: false,
        }
    }
}

impl Section for Raw {
    type Settings = Settings;

    fn convert<L>(self, lookup: &L) -> Result<Self::Settings, ConfigError>
    where
        L: EnvironmentLookup,
    {
        let (router, default_litellm_params, expose_router_debug_in_errors) =
            router_settings(self.router_settings, lookup)?;
        Ok(Settings {
            global: RequestTimeout::resolve_configured(
                self.litellm_settings.request_timeout,
                lookup,
            )?,
            router,
            deployments: deployment_settings(self.model_list, lookup)?,
            default_litellm_params,
            expose_router_debug_in_errors,
        })
    }
}

fn router_settings<L>(
    raw: RawRouter,
    lookup: &L,
) -> Result<(RouterTimeouts, JsonObject, bool), ConfigError>
where
    L: EnvironmentLookup,
{
    let timeout = resolve_number(raw.timeout, "router_settings.timeout", lookup, parse_float)?;
    let stream_timeout = resolve_number(
        raw.stream_timeout,
        "router_settings.stream_timeout",
        lookup,
        parse_float,
    )?;
    let defaults = defaults::resolve(raw.default_litellm_params, lookup)?;
    let expose_router_debug_in_errors = expose_flag(
        raw.expose_router_debug_in_errors,
        "router_settings.expose_router_debug_in_errors",
        lookup,
    )?;
    Ok((
        RouterTimeouts {
            timeout,
            stream_timeout,
            default_timeout: defaults.timeout,
            default_stream_timeout: defaults.stream_timeout,
        },
        defaults.values,
        expose_router_debug_in_errors,
    ))
}

// ProxyConfig resolves os.environ/ strings in router_settings before Router init; the text is then read as a flag.
fn expose_flag<L>(value: Option<RawFlag>, path: &str, lookup: &L) -> Result<bool, ConfigError>
where
    L: EnvironmentLookup,
{
    match value {
        None => Ok(false),
        Some(RawFlag::Boolean(flag)) => Ok(flag),
        Some(RawFlag::Text(text)) => {
            let variable = text.strip_prefix("os.environ/").map(str::to_owned);
            let resolved = resolve_string(text, path, lookup)?;
            let Some(variable) = variable else {
                return Err(ConfigError::InvalidScalar {
                    path: path.to_owned(),
                    value: false,
                });
            };
            let enabled = betterlite_env::flag(&variable, &resolved)?;
            Ok(matches!(enabled, Some(true)))
        }
        Some(RawFlag::Other(_)) => Err(ConfigError::InvalidScalar {
            path: path.to_owned(),
            value: false,
        }),
    }
}

fn deployment_settings<L>(
    raw: Vec<RawDeployment>,
    lookup: &L,
) -> Result<Vec<DeploymentTimeouts>, ConfigError>
where
    L: EnvironmentLookup,
{
    let mut deployments = Vec::with_capacity(raw.len());
    for (index, deployment) in raw.into_iter().enumerate() {
        let params = deployment.litellm_params;
        let prefix = format!("model_list.{index}.litellm_params");
        let timeout = resolve_number(
            params.timeout,
            &format!("{prefix}.timeout"),
            lookup,
            parse_float,
        )?;
        let stream_timeout = resolve_number(
            params.stream_timeout,
            &format!("{prefix}.stream_timeout"),
            lookup,
            parse_float,
        )?;
        let request_timeout = resolve_number(
            params.request_timeout,
            &format!("{prefix}.request_timeout"),
            lookup,
            parse_float,
        )?;
        deployments.push(DeploymentTimeouts {
            timeout,
            stream_timeout,
            request_timeout,
        });
    }
    Ok(deployments)
}
