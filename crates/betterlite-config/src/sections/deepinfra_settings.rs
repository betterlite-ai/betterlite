use crate::loader::{ConfigError, EnvironmentLookup};
use crate::sections::Section;
use serde::Deserialize;

pub const DEFAULT_MINIMUM_TEMPERATURE: f64 = 0.0001;

#[derive(Debug, Default, Deserialize)]
pub struct Raw {
    #[serde(default)]
    litellm_settings: RawLiteLlmSettings,
}

#[derive(Debug, Default, Deserialize)]
struct RawLiteLlmSettings {
    drop_params: Option<bool>,
}

#[derive(Debug, Clone)]
pub struct Settings {
    pub min_non_zero_temperature: f64,
    pub drop_params: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            min_non_zero_temperature: DEFAULT_MINIMUM_TEMPERATURE,
            drop_params: false,
        }
    }
}

impl Section for Raw {
    type Settings = Settings;

    fn convert<L>(self, lookup: &L) -> Result<Self::Settings, ConfigError>
    where
        L: EnvironmentLookup,
    {
        let text = lookup
            .lookup("MIN_NON_ZERO_TEMPERATURE")
            .unwrap_or_default();
        let minimum = betterlite_env::number::<f64>("MIN_NON_ZERO_TEMPERATURE", &text)?
            .unwrap_or(DEFAULT_MINIMUM_TEMPERATURE);
        let environment_drop = betterlite_env::flag(
            "LITELLM_DROP_PARAMS",
            &lookup.lookup("LITELLM_DROP_PARAMS").unwrap_or_default(),
        )?;
        Ok(Settings {
            min_non_zero_temperature: minimum,
            drop_params: self
                .litellm_settings
                .drop_params
                .or(environment_drop)
                .unwrap_or(false),
        })
    }
}
