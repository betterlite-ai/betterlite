mod tests;

use serde::Deserialize;

use crate::loader::{ConfigError, EnvironmentLookup};
use crate::sections::Section;
use crate::sections::resource_sdk_settings;

#[derive(Debug, Clone, Default)]
pub struct Payload {
    pub resources: resource_sdk_settings::Settings,
}

// every section's snapshot is live on the loader's stack, so this section's values hang off a box
pub type Settings = Box<Payload>;

#[derive(Debug, Default, Deserialize)]
pub struct Raw {
    #[serde(default)]
    pub litellm_settings: Box<resource_sdk_settings::RawSettings>,
}

impl Section for Raw {
    type Settings = Settings;

    fn convert<L>(self, lookup: &L) -> Result<Self::Settings, ConfigError>
    where
        L: EnvironmentLookup,
    {
        let resources = resource_sdk_settings::Raw {
            settings: *self.litellm_settings,
        }
        .convert(lookup)?;
        Ok(Box::new(Payload { resources }))
    }
}
