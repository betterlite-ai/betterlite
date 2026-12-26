mod tests;

use serde::Deserialize;
use serde::de::IgnoredAny;

use crate::loader::{ConfigError, EnvironmentLookup};
use crate::resolve::resolve_string;
use crate::sections::Section;

const HEALTHY_ONLY_PATH: &str = "general_settings.model_list_healthy_only";
const TEAM_PUBLIC_NAMES_PATH: &str = "general_settings.use_team_public_model_name";

#[derive(Debug, Default, Deserialize)]
pub struct Raw {
    #[serde(default)]
    general_settings: RawGeneral,
}

#[derive(Debug, Default, Deserialize)]
struct RawGeneral {
    model_list_healthy_only: Option<RawSetting>,
    use_team_public_model_name: Option<RawSetting>,
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum RawSetting {
    Boolean(bool),
    Text(String),
    Other(IgnoredAny),
}

// model_list_healthy_only filters every model listing; use_team_public_model_name shows team rows under their public name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Settings {
    pub model_list_healthy_only: bool,
    pub use_team_public_model_name: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            model_list_healthy_only: false,
            use_team_public_model_name: true,
        }
    }
}

impl Section for Raw {
    type Settings = Settings;

    fn convert<L>(self, lookup: &L) -> Result<Self::Settings, ConfigError>
    where
        L: EnvironmentLookup,
    {
        Ok(Settings {
            model_list_healthy_only: setting(
                self.general_settings.model_list_healthy_only,
                HEALTHY_ONLY_PATH,
                false,
                lookup,
            )?,
            use_team_public_model_name: setting(
                self.general_settings.use_team_public_model_name,
                TEAM_PUBLIC_NAMES_PATH,
                true,
                lookup,
            )?,
        })
    }
}

// LiteLLM reads model_list_healthy_only with `is True` (default false) and use_team_public_model_name with `is not False` (default true); only a real YAML bool counts, and an os.environ/ reference is read as a bool flag where empty counts as unset.
fn setting<L>(
    value: Option<RawSetting>,
    path: &str,
    default: bool,
    lookup: &L,
) -> Result<bool, ConfigError>
where
    L: EnvironmentLookup,
{
    match value {
        None | Some(RawSetting::Other(_)) => Ok(default),
        Some(RawSetting::Boolean(enabled)) => Ok(enabled),
        Some(RawSetting::Text(text)) => {
            let variable = text.strip_prefix("os.environ/").map(str::to_owned);
            let resolved = resolve_string(text, path, lookup)?;
            let Some(name) = variable else {
                return Ok(default);
            };
            Ok(betterlite_env::flag(&name, &resolved)?.unwrap_or(default))
        }
    }
}
