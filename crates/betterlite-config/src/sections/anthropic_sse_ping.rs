use serde::Deserialize;

use crate::loader::{ConfigError, EnvironmentLookup};
use crate::sections::Section;
use crate::sections::assistant_keepalive::{PingSetting, RawValue, ping_setting};

mod tests;

const KEY: &str = "litellm_settings.anthropic_sse_ping_interval_seconds";
// litellm.anthropic_sse_ping_interval_seconds, so /v1/messages streams ping unless the config turns them off
const DEFAULT_SECONDS: f64 = 15.0;

#[derive(Debug, Default, Deserialize)]
pub struct Raw {
    #[serde(default)]
    litellm_settings: RawLiteLlm,
}

#[derive(Debug, Default, Deserialize)]
struct RawLiteLlm {
    #[serde(rename = "anthropic_sse_ping_interval_seconds")]
    interval: Option<RawValue>,
}

// B7324's PingSetting is the float | str value, so the generator takes this interval as it is
#[derive(Debug, Clone, PartialEq)]
pub struct Settings {
    pub interval: PingSetting,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            interval: PingSetting::Seconds(DEFAULT_SECONDS),
        }
    }
}

impl Section for Raw {
    type Settings = Settings;

    fn convert<L>(self, lookup: &L) -> Result<Self::Settings, ConfigError>
    where
        L: EnvironmentLookup,
    {
        // docs/compatibility.md: an absent or null key takes LiteLLM's default
        let Some(value) = self.litellm_settings.interval else {
            return Ok(Settings::default());
        };
        Ok(Settings {
            interval: ping_setting(value, KEY, lookup)?,
        })
    }
}
