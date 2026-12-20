use crate::loader::{ConfigError, EnvironmentLookup};
use crate::sections::Section;
use serde::Deserialize;
use serde::de::IgnoredAny;
use std::collections::BTreeMap;
use std::time::Duration;
mod tests;

#[derive(Default, Deserialize)]
#[serde(transparent)]
pub struct Raw(pub BTreeMap<String, Box<IgnoredAny>>);
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Settings {
    pub ttl: Duration,
}
impl Default for Settings {
    fn default() -> Self {
        Self {
            ttl: Duration::from_secs(60),
        }
    }
}
impl Section for Raw {
    type Settings = Settings;
    fn convert<L>(self, lookup: &L) -> Result<Settings, ConfigError>
    where
        L: EnvironmentLookup,
    {
        let Some(text) = lookup
            .lookup("LITELLM_MCP_DISCOVERY_CACHE_TTL")
            .filter(|text| !text.is_empty())
        else {
            return Ok(Settings::default());
        };
        let seconds = text
            .trim()
            .parse::<f64>()
            .ok()
            .filter(|seconds| seconds.is_finite() && *seconds >= 0.0_f64);
        let Some(valid) = seconds else {
            tracing::warn!("Invalid LITELLM_MCP_DISCOVERY_CACHE_TTL; using 60 seconds");
            return Ok(Settings::default());
        };
        Ok(Settings {
            ttl: Duration::try_from_secs_f64(valid).unwrap_or(Duration::MAX),
        })
    }
}
