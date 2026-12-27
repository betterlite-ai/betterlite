use crate::loader::{ConfigError, EnvironmentLookup};
use crate::sections::Section;
use crate::sections::settings::JsonValue;
use rust_decimal::prelude::ToPrimitive as _;
use serde::Deserialize;

mod tests;

const THROTTLE_PATH: &str = "litellm_settings.budget_exceeded_throttle_percentage";

#[derive(Debug, Default, Deserialize)]
pub struct Raw {
    #[serde(default)]
    litellm_settings: RawSettings,
}

#[derive(Debug, Default, Deserialize)]
struct RawSettings {
    #[serde(rename = "budget_exceeded_throttle_percentage")]
    budget_exceeded_throttle_pct: Option<RawSetting>,
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
pub enum RawSetting {
    Integer(i64),
    Float(f64),
    Text(String),
    Boolean(bool),
}

// the consumer validates the fraction, so an out-of-range or nonfinite value stays as configured
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Settings {
    pub throttle_pct: Option<f64>,
}

impl Section for Raw {
    type Settings = Settings;

    fn convert<L>(self, lookup: &L) -> Result<Self::Settings, ConfigError>
    where
        L: EnvironmentLookup,
    {
        let configured = match self.litellm_settings.budget_exceeded_throttle_pct {
            None | Some(RawSetting::Boolean(_)) => None,
            Some(RawSetting::Integer(value)) => value.to_f64(),
            Some(RawSetting::Float(value)) => Some(value),
            Some(RawSetting::Text(text)) => text_value(&text, THROTTLE_PATH, lookup)?,
        };
        Ok(Settings {
            throttle_pct: configured,
        })
    }
}

// a stored litellm_settings row holds the number, flag or text the config file does, so it goes through the same convert
pub fn parse_throttle_pct<L>(value: &JsonValue, lookup: &L) -> Result<Option<f64>, ConfigError>
where
    L: EnvironmentLookup,
{
    let setting = RawSetting::deserialize(value).map_err(|_error| ConfigError::InvalidScalar {
        path: THROTTLE_PATH.to_owned(),
        value: false,
    })?;
    let raw = Raw {
        litellm_settings: RawSettings {
            budget_exceeded_throttle_pct: Some(setting),
        },
    };
    Ok(raw.convert(lookup)?.throttle_pct)
}

fn text_value<L>(text: &str, path: &str, lookup: &L) -> Result<Option<f64>, ConfigError>
where
    L: EnvironmentLookup,
{
    // LiteLLM keeps a plain string in the global and its type check disables throttling
    let Some(name) = text.strip_prefix("os.environ/") else {
        return Ok(None);
    };
    let Some(value) = lookup.lookup(name) else {
        return Err(ConfigError::MissingEnvironment {
            variable: name.to_owned(),
            path: path.to_owned(),
        });
    };
    Ok(betterlite_env::number::<f64>(name, &value)?)
}
