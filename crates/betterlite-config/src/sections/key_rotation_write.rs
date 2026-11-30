#[path = "key_rotation_write/tests.rs"]
mod tests;

use betterlite_env::number;

use crate::loader::{ConfigError, EnvironmentLookup};
use crate::sections::Section;
use crate::sections::auth_context_sources::DEFAULT_MINIMUM_KEY_LENGTH;

pub const DEFAULT_GENERATED_KEY_LENGTH: i64 = 16;
pub const DEFAULT_GRACE_PERIOD: &str = "";

// An environment-only section keeps a skipped unit so the YAML loader still sees a map.
#[derive(Debug, Default, serde::Deserialize)]
pub struct Raw {
    #[serde(skip)]
    _unused: (),
}

#[derive(Debug, Clone)]
pub struct Settings {
    pub minimum_custom_key_length: i64,
    pub generated_key_length: i64,
    pub grace_period: String,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            minimum_custom_key_length: DEFAULT_MINIMUM_KEY_LENGTH,
            generated_key_length: DEFAULT_GENERATED_KEY_LENGTH,
            grace_period: String::from(DEFAULT_GRACE_PERIOD),
        }
    }
}

impl Settings {
    // grace_period or LITELLM_KEY_ROTATION_GRACE_PERIOD; an empty request value cannot force immediate revoke
    #[must_use]
    pub fn grace_period_for<'request>(
        &'request self,
        request: Option<&'request str>,
    ) -> &'request str {
        request
            .filter(|value| !value.is_empty())
            .unwrap_or(self.grace_period.as_str())
    }
}

impl Section for Raw {
    type Settings = Settings;
    fn convert<L>(self, lookup: &L) -> Result<Self::Settings, ConfigError>
    where
        L: EnvironmentLookup,
    {
        Ok(Settings {
            minimum_custom_key_length: match lookup.lookup("MINIMUM_CUSTOM_KEY_LENGTH") {
                None => DEFAULT_MINIMUM_KEY_LENGTH,
                Some(text) => number::<i64>("MINIMUM_CUSTOM_KEY_LENGTH", &text)?
                    .unwrap_or(DEFAULT_MINIMUM_KEY_LENGTH),
            },
            generated_key_length: match lookup.lookup("LENGTH_OF_LITELLM_GENERATED_KEY") {
                None => DEFAULT_GENERATED_KEY_LENGTH,
                Some(text) => number::<i64>("LENGTH_OF_LITELLM_GENERATED_KEY", &text)?
                    .unwrap_or(DEFAULT_GENERATED_KEY_LENGTH),
            },
            grace_period: lookup
                .lookup("LITELLM_KEY_ROTATION_GRACE_PERIOD")
                .unwrap_or_else(|| String::from(DEFAULT_GRACE_PERIOD)),
        })
    }
}
