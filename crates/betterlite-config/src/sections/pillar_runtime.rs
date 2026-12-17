mod tests;

use secrecy::SecretString;
use serde::Deserialize;

use crate::loader::{ConfigError, EnvironmentLookup};
use crate::sections::Section;

#[derive(Debug, Default, Deserialize)]
pub struct Raw {
    #[serde(skip)]
    _unused: (),
}

#[derive(Debug, Clone, Default)]
pub struct Settings {
    pub api_key: Option<SecretString>,
    pub api_base: Option<String>,
    pub on_flagged_action: Option<String>,
    pub async_mode: Option<String>,
    pub persist_session: Option<String>,
    pub include_scanners: Option<String>,
    pub include_evidence: Option<String>,
    pub fallback_on_error: Option<String>,
    pub timeout: Option<String>,
}

impl Section for Raw {
    type Settings = Settings;

    fn convert<L>(self, lookup: &L) -> Result<Settings, ConfigError>
    where
        L: EnvironmentLookup,
    {
        let read = |name| lookup.lookup(name).filter(|text| !text.is_empty());
        Ok(Settings {
            api_key: read("PILLAR_API_KEY").map(SecretString::from),
            api_base: read("PILLAR_API_BASE"),
            on_flagged_action: read("PILLAR_ON_FLAGGED_ACTION"),
            async_mode: read("PILLAR_ASYNC"),
            persist_session: read("PILLAR_PERSIST"),
            include_scanners: read("PILLAR_INCLUDE_SCANNERS"),
            include_evidence: read("PILLAR_INCLUDE_EVIDENCE"),
            fallback_on_error: read("PILLAR_FALLBACK_ON_ERROR"),
            timeout: read("PILLAR_TIMEOUT"),
        })
    }
}
