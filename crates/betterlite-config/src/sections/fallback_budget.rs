use serde::Deserialize;

use crate::loader::{ConfigError, EnvironmentLookup};
use crate::sections::Section;
use crate::sections::settings::JsonValue;

const ENFORCE_FALLBACK_PATH: &str = "general_settings.enforce_fallback_budget";

#[derive(Debug, Default, Deserialize)]
pub struct Raw {
    #[serde(default)]
    general_settings: RawGeneral,
}

#[derive(Debug, Default, Deserialize)]
struct RawGeneral {
    #[serde(default, rename = "enforce_fallback_budget")]
    enforce_fallback_budget: Option<JsonValue>,
}

#[derive(Debug, Clone)]
pub struct Settings {
    pub enforce_fallback_budget: bool,
}

// _FallbackBudgetSettings' pinned default: an unconfigured proxy enforces, since the unguarded fallback is the leak this closes
impl Default for Settings {
    fn default() -> Self {
        Self {
            enforce_fallback_budget: true,
        }
    }
}

impl Section for Raw {
    type Settings = Settings;

    fn convert<L>(self, _lookup: &L) -> Result<Self::Settings, ConfigError>
    where
        L: EnvironmentLookup,
    {
        // the loader hands the scalar over as written, so a quoted "true" is still a string and is rejected here
        let enforce_fallback_budget = match self.general_settings.enforce_fallback_budget {
            None | Some(JsonValue::Null) => true,
            Some(JsonValue::Bool(enforce)) => enforce,
            Some(
                JsonValue::String(_)
                | JsonValue::Number(_)
                | JsonValue::Array(_)
                | JsonValue::Object(_),
            ) => {
                return Err(ConfigError::InvalidScalar {
                    path: ENFORCE_FALLBACK_PATH.to_owned(),
                    value: false,
                });
            }
        };
        Ok(Settings {
            enforce_fallback_budget,
        })
    }
}

mod tests;
