use crate::loader::{ConfigError, EnvironmentLookup};
use crate::sections::Section;
use serde::de::IgnoredAny;
use std::collections::BTreeMap;
mod tests;

// litellm/proxy/hooks/__init__.py reads this at import and lowercases the text
pub const LEGACY_RATE_LIMITING_VARIABLE: &str = "LEGACY_MULTI_INSTANCE_RATE_LIMITING";

// env-only section: the loader reports every key, and the box keeps the map value type non-zero-sized for clippy
#[derive(Default, serde::Deserialize)]
#[serde(transparent)]
pub struct Raw(pub BTreeMap<String, Box<IgnoredAny>>);

#[derive(Debug, Clone, Default)]
pub struct Settings {
    pub legacy_rate_limiting: bool,
}

impl Section for Raw {
    type Settings = Settings;

    fn convert<L: EnvironmentLookup>(self, lookup: &L) -> Result<Settings, ConfigError> {
        let text = lookup.lookup(LEGACY_RATE_LIMITING_VARIABLE);
        Ok(Settings {
            legacy_rate_limiting: text.is_some_and(|value| value.to_lowercase() == "true"),
        })
    }
}
