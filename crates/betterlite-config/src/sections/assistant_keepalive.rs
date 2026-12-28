use serde::Deserialize;
use serde::de::IgnoredAny;

use crate::loader::{ConfigError, EnvironmentLookup};
use crate::raw::RawNumber;
use crate::resolve::resolve_string;
use crate::sections::Section;

mod tests;

const KEY: &str = "litellm_settings.sse_keepalive_ping_interval_seconds";

#[derive(Debug, Default, Deserialize)]
pub struct Raw {
    #[serde(default)]
    litellm_settings: RawLiteLlm,
    #[serde(default)]
    model_list: Vec<RawDeployment>,
}

#[derive(Debug, Deserialize)]
struct RawDeployment {
    #[serde(default)]
    litellm_params: RawParams,
}

#[derive(Debug, Default, Deserialize)]
struct RawParams {
    keepalive_seconds: Option<RawValue>,
}

#[derive(Debug, Default, Deserialize)]
struct RawLiteLlm {
    #[serde(rename = "sse_keepalive_ping_interval_seconds")]
    ping_interval: Option<RawValue>,
}

// a number is the interval and any other shape is a load error that names the field
#[derive(Debug, Deserialize)]
#[serde(untagged)]
pub(crate) enum RawValue {
    Number(RawNumber),
    Other(IgnoredAny),
}

#[derive(Debug, Clone, PartialEq)]
pub enum PingSetting {
    Seconds(f64),
    Text(String),
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Settings {
    // ast-grep-ignore: no-long-names
    pub sse_keepalive_ping_interval_seconds: Option<PingSetting>,
    pub deployments: Vec<Option<PingSetting>>,
}

impl Section for Raw {
    type Settings = Settings;

    fn convert<L>(self, lookup: &L) -> Result<Self::Settings, ConfigError>
    where
        L: EnvironmentLookup,
    {
        let ping_interval = self
            .litellm_settings
            .ping_interval
            .map(|value| ping_setting(value, KEY, lookup))
            .transpose()?;
        // An unset row still counts when the router checks whether a model's deployments agree.
        let mut deployments = Vec::with_capacity(self.model_list.len());
        for (index, deployment) in self.model_list.into_iter().enumerate() {
            let interval = deployment
                .litellm_params
                .keepalive_seconds
                .map(|value| {
                    let path = format!("model_list.{index}.litellm_params.keepalive_seconds");
                    ping_setting(value, &path, lookup)
                })
                .transpose()?;
            deployments.push(interval);
        }
        Ok(Settings {
            // ast-grep-ignore: no-long-names
            sse_keepalive_ping_interval_seconds: ping_interval,
            deployments,
        })
    }
}

// anthropic_sse_ping reads the same float | str key shape, so both sections convert through this one
pub(crate) fn ping_setting<L>(
    value: RawValue,
    key: &str,
    lookup: &L,
) -> Result<PingSetting, ConfigError>
where
    L: EnvironmentLookup,
{
    match value {
        RawValue::Number(RawNumber::Integer(integer)) => Ok(PingSetting::Seconds(
            integer
                .to_string()
                .parse::<f64>()
                .map_err(|source| ConfigError::InvalidFloat {
                    path: key.to_owned(),
                    source,
                })?,
        )),
        RawValue::Number(RawNumber::Float(float)) => Ok(PingSetting::Seconds(float)),
        // the reader's coerce_keepalive_interval parses this later, so nan and inf stay as written
        RawValue::Number(RawNumber::Text(text)) => {
            Ok(PingSetting::Text(resolve_string(text, key, lookup)?))
        }
        RawValue::Number(RawNumber::Boolean(enabled)) => Err(ConfigError::InvalidScalar {
            path: key.to_owned(),
            value: enabled,
        }),
        RawValue::Other(_) => Err(ConfigError::InvalidScalar {
            path: key.to_owned(),
            value: false,
        }),
    }
}
