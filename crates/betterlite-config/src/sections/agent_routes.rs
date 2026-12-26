use serde::Deserialize;

use crate::loader::{ConfigError, EnvironmentLookup};
use crate::sections::Section;

mod tests;

// JWT_ISSUER and JWT_AUDIENCE come from jwt_verification and the two MICROSOFT_* values from auth_context_sources
#[derive(Debug, Default, Deserialize)]
pub struct Raw {
    #[serde(default)]
    litellm_settings: RawSettings,
}

#[derive(Debug, Default, Deserialize)]
struct RawSettings {
    public_agent_groups: Option<Vec<String>>,
}

// None is LiteLLM's default until a make_public call sets the list; an explicit empty list stays empty
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Settings {
    pub public_agent_groups: Option<Vec<String>>,
}

impl Section for Raw {
    type Settings = Settings;

    fn convert<L>(self, _lookup: &L) -> Result<Self::Settings, ConfigError>
    where
        L: EnvironmentLookup,
    {
        Ok(Settings {
            // LiteLLM resolves os.environ/ only in mapping values, so a list entry stays the literal text
            public_agent_groups: self.litellm_settings.public_agent_groups,
        })
    }
}
