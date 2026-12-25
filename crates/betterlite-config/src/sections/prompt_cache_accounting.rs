use serde::Deserialize;
use serde::de::IgnoredAny;

use crate::loader::{ConfigError, EnvironmentLookup};
use crate::resolve::resolve_string;
use crate::sections::Section;

mod tests;

const TTL_PATH: &str = "litellm_settings.anthropic_prompt_caching_ttl";
const TTL_ENVIRONMENT_VARIABLE: &str = "LITELLM_ANTHROPIC_PROMPT_CACHING_TTL";
const ENABLE_ENVIRONMENT_VARIABLE: &str = "LITELLM_ENABLE_ANTHROPIC_PROMPT_CACHING";

#[derive(Debug, Default, Deserialize)]
pub struct Raw {
    #[serde(default)]
    litellm_settings: RawSettings,
}

// LiteLLM sets the raw value on the module and its hook asks `is not True`, so only a YAML true turns caching on
#[derive(Debug, Default, Deserialize)]
#[serde(untagged)]
enum RawSwitch {
    #[default]
    #[serde(skip_deserializing)]
    Absent,
    Flag(bool),
    Other(IgnoredAny),
}

#[derive(Debug, Default, Deserialize)]
struct RawSettings {
    anthropic_prompt_caching_ttl: Option<String>,
    #[serde(default, rename = "enable_anthropic_prompt_caching")]
    enabled: RawSwitch,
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
    pub ttl: Option<CacheTtl>,
    pub enabled: bool,
}

impl Section for Raw {
    type Settings = Settings;

    fn convert<L>(self, lookup: &L) -> Result<Self::Settings, ConfigError>
    where
        L: EnvironmentLookup,
    {
        let enabled = match self.litellm_settings.enabled {
            RawSwitch::Flag(flag) => flag,
            RawSwitch::Other(_value) => false,
            // litellm/__init__.py lowercases the variable and compares it with "true", without trimming it
            RawSwitch::Absent => lookup
                .lookup(ENABLE_ENVIRONMENT_VARIABLE)
                .is_some_and(|value| value.to_lowercase() == "true"),
        };
        let configured = match self.litellm_settings.anthropic_prompt_caching_ttl {
            Some(text) => Some(resolve_string(text, TTL_PATH, lookup)?),
            // LiteLLM reads the variable once at import and the config value overrides it, so the variable only supplies the default.
            None => lookup.lookup(TTL_ENVIRONMENT_VARIABLE),
        };
        Ok(Settings {
            ttl: configured.as_deref().and_then(ttl_from_setting),
            enabled,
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
