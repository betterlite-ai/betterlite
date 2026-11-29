#[path = "key_persistence/tests.rs"]
mod tests;

use betterlite_env::number;

use crate::loader::{ConfigError, EnvironmentLookup};
use crate::sections::Section;

pub const DEFAULT_GENERATED_KEY_LENGTH: usize = 16;
pub const DISABLE_KEY_NAME_DEFAULT: bool = false;

// None means the variable is unset; Some("") means it is set to an empty string, as os.getenv reads it.
#[derive(Debug, Default, serde::Deserialize)]
pub struct Raw {
    // A skipped unit keeps the environment-only section map-shaped for the YAML loader.
    #[serde(skip)]
    _unused: (),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Settings {
    pub disable_key_name: bool,
    pub generated_key_length: usize,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            disable_key_name: DISABLE_KEY_NAME_DEFAULT,
            generated_key_length: DEFAULT_GENERATED_KEY_LENGTH,
        }
    }
}

impl Section for Raw {
    type Settings = Settings;

    fn convert<L>(self, lookup: &L) -> Result<Self::Settings, ConfigError>
    where
        L: EnvironmentLookup,
    {
        // get_secret runs str_to_bool: only "true" in any case suppresses the name, and every other spelling is false
        let disable_key_name = lookup
            .lookup("DISABLE_KEY_NAME")
            .is_some_and(|text| text.trim().eq_ignore_ascii_case("true"));
        let generated_key_length = lookup
            .lookup("LENGTH_OF_LITELLM_GENERATED_KEY")
            .map(|text| number::<usize>("LENGTH_OF_LITELLM_GENERATED_KEY", &text))
            .transpose()?
            .flatten()
            .unwrap_or(DEFAULT_GENERATED_KEY_LENGTH);
        Ok(Settings {
            disable_key_name,
            generated_key_length,
        })
    }
}
