use serde::Deserialize;

use crate::loader::{ConfigError, EnvironmentLookup};
use crate::sections::{Section, auth_backend_dispatch};

mod tests;

// Share the switch decoder with authentication. The custom-auth section already resolves its own override.
#[derive(Debug, Default, Deserialize)]
#[serde(transparent)]
pub struct Raw(auth_backend_dispatch::Raw);

#[derive(Debug, Clone, Copy, Default)]
pub struct Settings {
    pub modes: auth_backend_dispatch::Settings,
}

impl Section for Raw {
    type Settings = Settings;

    fn convert<L>(self, lookup: &L) -> Result<Settings, ConfigError>
    where
        L: EnvironmentLookup,
    {
        let modes = self.0.convert(lookup)?;
        Ok(Settings { modes })
    }
}
