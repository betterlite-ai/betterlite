mod tests;

use serde::Deserialize;
use serde::de::IgnoredAny;

use crate::loader::{ConfigError, EnvironmentLookup};
use crate::sections::Section;

const OUTPUT_PARSE_PII_PATH: &str = "litellm_settings.output_parse_pii";
const PRESIDIO_LOGGING_ONLY_PATH: &str = "litellm_settings.presidio_logging_only";

#[derive(Debug, Default, Deserialize)]
pub struct Raw {
    #[serde(default, rename = "litellm_settings")]
    settings: RawSettings,
}

#[derive(Debug, Default, Deserialize)]
struct RawSettings {
    output_parse_pii: Option<RawFlag>,
    presidio_logging_only: Option<RawFlag>,
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum RawFlag {
    Boolean(bool),
    Other(IgnoredAny),
}

// LiteLLM's module-level litellm.output_parse_pii and the presidio callback's presidio_logging_only, read from litellm_settings
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Settings {
    pub output_parse_pii: bool,
    // the presidio callback passes None on as logging_only, so an absent key differs from false
    pub presidio_logging_only: Option<bool>,
}

impl Section for Raw {
    type Settings = Settings;

    fn convert<L>(self, _lookup: &L) -> Result<Self::Settings, ConfigError>
    where
        L: EnvironmentLookup,
    {
        Ok(Settings {
            output_parse_pii: flag(
                self.settings.output_parse_pii.as_ref(),
                OUTPUT_PARSE_PII_PATH,
            )?
            .unwrap_or(false),
            presidio_logging_only: flag(
                self.settings.presidio_logging_only.as_ref(),
                PRESIDIO_LOGGING_ONLY_PATH,
            )?,
        })
    }
}

fn flag(raw: Option<&RawFlag>, path: &str) -> Result<Option<bool>, ConfigError> {
    match raw {
        None => Ok(None),
        Some(RawFlag::Boolean(value)) => Ok(Some(*value)),
        Some(RawFlag::Other(_)) => Err(ConfigError::InvalidScalar {
            path: path.to_owned(),
            value: false,
        }),
    }
}
