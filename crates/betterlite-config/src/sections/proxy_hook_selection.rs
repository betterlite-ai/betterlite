use crate::loader::{ConfigError, EnvironmentLookup};
use crate::sections::Section;

mod tests;

// litellm/proxy/hooks/__init__.py reads this at import and lowercases the text
pub const LEGACY_RATE_LIMITING_VARIABLE: &str = "LEGACY_MULTI_INSTANCE_RATE_LIMITING";

#[derive(Debug, Default, serde::Deserialize)]
pub struct Raw {}

#[derive(Debug, Clone, Default)]
pub struct Settings {
    pub legacy_multi_instance_rate_limiting: bool,
}

impl Section for Raw {
    type Settings = Settings;

    fn convert<L>(self, lookup: &L) -> Result<Settings, ConfigError>
    where
        L: EnvironmentLookup,
    {
        let text = lookup
            .lookup(LEGACY_RATE_LIMITING_VARIABLE)
            .unwrap_or_else(|| "false".to_owned());
        Ok(Settings {
            legacy_multi_instance_rate_limiting: text.to_lowercase() == "true",
        })
    }
}
