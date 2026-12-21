use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_reporting::safe_proxy_config::ConfigValue;
use serde::Deserialize;
use serde_json::Number;

use crate::env_integer::timeout::RequestTimeout;
use crate::loader::{ConfigError, EnvironmentLookup};
use crate::raw::RawNumber;
use crate::resolve::{parse_float, resolve_number};
use crate::sections::Section;
use crate::types::Config;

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
    default_litellm_params: Option<ConfigValue>,
}

#[derive(Debug, Default)]
struct RawDefaultParams {
    timeout: Option<RawNumber>,
    stream_timeout: Option<RawNumber>,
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
        }
    }
}

impl Section for Raw {
    type Settings = Settings;

    fn convert<L>(self, lookup: &L) -> Result<Self::Settings, ConfigError>
    where
        L: EnvironmentLookup,
    {
        Ok(Settings {
            global: RequestTimeout::resolve_configured(
                self.litellm_settings.request_timeout,
                lookup,
            )?,
            router: router_settings(self.router_settings, lookup)?,
            deployments: deployment_settings(self.model_list, lookup)?,
        })
    }
}

fn router_settings<L>(raw: RawRouter, lookup: &L) -> Result<RouterTimeouts, ConfigError>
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
    let defaults = default_params(raw.default_litellm_params)?;
    let default_timeout = resolve_number(
        defaults.timeout,
        "router_settings.default_litellm_params.timeout",
        lookup,
        parse_float,
    )?;
    let default_stream_timeout = resolve_number(
        defaults.stream_timeout,
        "router_settings.default_litellm_params.stream_timeout",
        lookup,
        parse_float,
    )?;
    Ok(RouterTimeouts {
        timeout,
        stream_timeout,
        default_timeout,
        default_stream_timeout,
    })
}

// LiteLLM keeps every default_litellm_params key; routing_timeouts validates the map and resolves only its two timeout keys.
fn default_params(value: Option<ConfigValue>) -> Result<RawDefaultParams, ConfigError> {
    match value {
        None | Some(ConfigValue::Null) => Ok(RawDefaultParams::default()),
        Some(ConfigValue::Object(fields)) => Ok(RawDefaultParams {
            timeout: raw_number(
                fields.get("timeout"),
                "router_settings.default_litellm_params.timeout",
            )?,
            stream_timeout: raw_number(
                fields.get("stream_timeout"),
                "router_settings.default_litellm_params.stream_timeout",
            )?,
        }),
        Some(
            ConfigValue::Bool(_)
            | ConfigValue::Number(_)
            | ConfigValue::Text(_)
            | ConfigValue::List(_),
        ) => Err(ConfigError::InvalidScalar {
            path: "router_settings.default_litellm_params".to_owned(),
            value: false,
        }),
    }
}

fn raw_number(value: Option<&ConfigValue>, path: &str) -> Result<Option<RawNumber>, ConfigError> {
    match value {
        None | Some(ConfigValue::Null) => Ok(None),
        Some(ConfigValue::Bool(flag)) => Ok(Some(RawNumber::Boolean(*flag))),
        Some(ConfigValue::Number(number)) => Ok(Some(raw_number_value(number, path)?)),
        Some(ConfigValue::Text(text)) => Ok(Some(RawNumber::Text(text.clone()))),
        Some(ConfigValue::List(_) | ConfigValue::Object(_)) => Err(ConfigError::InvalidScalar {
            path: path.to_owned(),
            value: false,
        }),
    }
}

fn raw_number_value(number: &Number, path: &str) -> Result<RawNumber, ConfigError> {
    if let Some(integer) = number.as_i64() {
        return Ok(RawNumber::Integer(integer));
    }
    if let Some(float) = number.as_f64() {
        return Ok(RawNumber::Float(float));
    }
    Err(ConfigError::InvalidScalar {
        path: path.to_owned(),
        value: false,
    })
}

// ProxyConfig resolves os.environ/ strings under router_settings before Router init; the raw document keeps the text and reads it again with the same lookup here.
#[must_use]
pub fn default_litellm_params(config: &Config, lookup: &dyn EnvironmentLookup) -> JsonObject {
    let Some(ConfigValue::Object(router)) = config.document.values.get("router_settings") else {
        return JsonObject::new();
    };
    let Some(ConfigValue::Object(fields)) = router.get("default_litellm_params") else {
        return JsonObject::new();
    };
    fields
        .iter()
        .map(|(key, value)| (key.clone(), setting_value(value, lookup, true)))
        .collect()
}

fn setting_value(value: &ConfigValue, lookup: &dyn EnvironmentLookup, in_mapping: bool) -> Json {
    match value {
        ConfigValue::Null => Json::Null,
        ConfigValue::Bool(flag) => Json::Bool(*flag),
        ConfigValue::Number(number) => Json::Number(number.clone()),
        ConfigValue::Text(text) => {
            let Some(name) = text.strip_prefix("os.environ/") else {
                return Json::Text(text.clone());
            };
            if !in_mapping {
                return Json::Text(text.clone());
            }
            lookup
                .lookup(name)
                .filter(|entry| !entry.trim().is_empty())
                .map_or(Json::Null, Json::Text)
        }
        ConfigValue::List(items) => Json::List(
            items
                .iter()
                .map(|item| {
                    let item_mapping = in_mapping && matches!(item, ConfigValue::Object(_));
                    setting_value(item, lookup, item_mapping)
                })
                .collect(),
        ),
        ConfigValue::Object(fields) => Json::Object(
            fields
                .iter()
                .map(|(key, item)| (key.clone(), setting_value(item, lookup, in_mapping)))
                .collect(),
        ),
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
