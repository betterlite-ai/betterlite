use serde::Deserialize;
use serde::de::IgnoredAny;

use crate::loader::{ConfigError, EnvironmentLookup};
use crate::sections::Section;

mod tests;

const STRIP_PATH: &str = "litellm_settings.strip_anthropic_total_tokens";

#[derive(Debug, Default, Deserialize)]
pub struct Raw {
    // a null or absent litellm_settings table holds no setting, as an empty one does
    #[serde(default)]
    litellm_settings: Option<RawLiteLlm>,
}

#[derive(Debug, Default, Deserialize)]
struct RawLiteLlm {
    strip_anthropic_total_tokens: Option<RawFlag>,
}

// The setting is read as the bool it is; a Python truthy would accept every non-empty value
#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum RawFlag {
    Boolean(bool),
    Other(IgnoredAny),
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Settings {
    pub strip_anthropic_total_tokens: bool,
}

impl Section for Raw {
    type Settings = Settings;

    fn convert<L>(self, _lookup: &L) -> Result<Self::Settings, ConfigError>
    where
        L: EnvironmentLookup,
    {
        let strip = match self
            .litellm_settings
            .and_then(|settings| settings.strip_anthropic_total_tokens)
        {
            None => false,
            Some(RawFlag::Boolean(flag)) => flag,
            Some(RawFlag::Other(_other)) => {
                return Err(ConfigError::InvalidScalar {
                    path: STRIP_PATH.to_owned(),
                    value: false,
                });
            }
        };
        Ok(Settings {
            strip_anthropic_total_tokens: strip,
        })
    }
}
