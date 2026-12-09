use serde::Deserialize;

use crate::loader::{ConfigError, EnvironmentLookup};
use crate::sections::Section;

#[path = "request_setup/tests.rs"]
mod tests;

#[derive(Debug, Default, Deserialize)]
pub struct Raw {
    #[serde(default)]
    general_settings: RawGeneral,
}

// the same bool-only declaration the auth-request-policy and trusted-network sections make for this key
#[derive(Debug, Default, Deserialize)]
struct RawGeneral {
    #[serde(default)]
    use_x_forwarded_for: Option<bool>,
}

// absent and null both leave the forwarded-for choice unconfigured, which the request stage reads as "no override"
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Settings {
    pub use_x_forwarded_for: Option<bool>,
}

impl Section for Raw {
    type Settings = Settings;

    fn convert<L>(self, _lookup: &L) -> Result<Settings, ConfigError>
    where
        L: EnvironmentLookup,
    {
        Ok(Settings {
            use_x_forwarded_for: self.general_settings.use_x_forwarded_for,
        })
    }
}
