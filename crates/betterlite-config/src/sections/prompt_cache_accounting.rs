use serde::Deserialize;

use crate::loader::{ConfigError, EnvironmentLookup};
use crate::resolve::{RawFlag, resolve_flag, resolve_string};
use crate::sections::Section;

mod tests;

const TTL_PATH: &str = "litellm_settings.anthropic_prompt_caching_ttl";
const TTL_ENVIRONMENT_VARIABLE: &str = "LITELLM_ANTHROPIC_PROMPT_CACHING_TTL";
const ENABLE_ENV: &str = "LITELLM_ENABLE_ANTHROPIC_PROMPT_CACHING";
const ENABLE_PATH: &str = "litellm_settings.enable_anthropic_prompt_caching";

#[derive(Debug, Default, Deserialize)]
pub struct Raw {
    #[serde(default)]
    litellm_settings: RawSettings,
}

#[derive(Debug, Default, Deserialize)]
struct RawSettings {
    #[serde(rename = "enable_anthropic_prompt_caching")]
    enabled: Option<RawFlag>,
    anthropic_prompt_caching_ttl: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CacheTtl {
    FiveMinutes,
    OneHour,
}

impl CacheTtl {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::FiveMinutes => "5m",
            Self::OneHour => "1h",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Settings {
    pub enabled: bool,
    pub ttl: Option<CacheTtl>,
}

impl Section for Raw {
    type Settings = Settings;

    fn convert<L>(self, lookup: &L) -> Result<Self::Settings, ConfigError>
    where
        L: EnvironmentLookup,
    {
        let configured = match self.litellm_settings.anthropic_prompt_caching_ttl {
            Some(text) => Some(resolve_string(text, TTL_PATH, lookup)?),
            // LiteLLM reads the variable once at import and the config value overrides it, so the variable only supplies the default.
            None => lookup.lookup(TTL_ENVIRONMENT_VARIABLE),
        };
        let enabled = match resolve_flag(self.litellm_settings.enabled, ENABLE_PATH, lookup) {
            Ok(flag) => flag,
            // Only a boolean true enables caching. A quoted literal is not a reference.
            Err(ConfigError::InvalidScalar { .. }) => Some(false),
            Err(error) => return Err(error),
        };
        Ok(Settings {
            // The import-time default accepts only the canonical spelling, without aliases or padding.
            enabled: enabled.unwrap_or_else(|| {
                lookup
                    .lookup(ENABLE_ENV)
                    .and_then(|text| {
                        let parsed = betterlite_env::flag(ENABLE_ENV, &text).ok()?;
                        parsed.filter(|flag| text.eq_ignore_ascii_case(&flag.to_string()))
                    })
                    .unwrap_or(false)
            }),
            ttl: configured.as_deref().and_then(ttl_from_setting),
        })
    }
}

// LiteLLM's Literal holds only these two spellings; any other value leaves Anthropic's 5-minute ephemeral default.
#[must_use]
pub fn ttl_from_setting(setting: &str) -> Option<CacheTtl> {
    match setting {
        "5m" => Some(CacheTtl::FiveMinutes),
        "1h" => Some(CacheTtl::OneHour),
        _ => None,
    }
}
