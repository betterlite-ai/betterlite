use serde::Deserialize;

use crate::loader::{ConfigError, EnvironmentLookup};
use crate::resolve::resolve_string;
use crate::sections::Section;
use crate::sections::settings::JsonValue;

mod tests;

const PRICING_PATH: &str = "litellm_settings.block_requests_for_models_without_pricing";
const TEAM_USER_BUDGET_PATH: &str = "general_settings.apply_user_budget_to_team_keys";
const ENV_MARKER: &str = "os.environ/";

#[derive(Debug, Default, Deserialize)]
pub struct Raw {
    #[serde(default)]
    general_settings: RawGeneral,
    #[serde(default)]
    litellm_settings: RawLitellm,
}

#[derive(Debug, Default, Deserialize)]
struct RawGeneral {
    #[serde(default)]
    apply_user_budget_to_team_keys: Option<RawFlag>,
}

#[derive(Debug, Default, Deserialize)]
struct RawLitellm {
    #[serde(default, rename = "block_requests_for_models_without_pricing")]
    block_unpriced: Option<RawFlag>,
}

// both keys are declared bools; the only text LiteLLM accepts in that place is an os.environ/ reference
#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum RawFlag {
    Literal(bool),
    Text(String),
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Settings {
    pub block_unpriced: bool,
    pub apply_user_budget_to_team_keys: bool,
}

impl Section for Raw {
    type Settings = Settings;

    fn convert<L>(self, lookup: &L) -> Result<Self::Settings, ConfigError>
    where
        L: EnvironmentLookup,
    {
        let pricing = resolve_flag(self.litellm_settings.block_unpriced, PRICING_PATH, lookup)?;
        let team_user = resolve_flag(
            self.general_settings.apply_user_budget_to_team_keys,
            TEAM_USER_BUDGET_PATH,
            lookup,
        )?;
        Ok(Settings {
            block_unpriced: pricing,
            // LiteLLM reads the setting with `is not True`, so only a stored true widens the personal user check
            apply_user_budget_to_team_keys: team_user,
        })
    }
}

// a stored litellm_settings row holds the bool or os.environ/ reference the config file does
pub fn parse_block_unpriced<L>(value: &JsonValue, lookup: &L) -> Result<bool, ConfigError>
where
    L: EnvironmentLookup,
{
    let parsed: RawFlag =
        serde_json::from_value(value.clone()).map_err(|_error| ConfigError::InvalidScalar {
            path: PRICING_PATH.to_owned(),
            value: false,
        })?;
    resolve_flag(Some(parsed), PRICING_PATH, lookup)
}

// an absent key and an empty environment value both mean the field's pinned false default
fn resolve_flag<L>(value: Option<RawFlag>, path: &str, lookup: &L) -> Result<bool, ConfigError>
where
    L: EnvironmentLookup,
{
    match value {
        None => Ok(false),
        Some(RawFlag::Literal(flag)) => Ok(flag),
        Some(RawFlag::Text(text)) => {
            let Some(reference) = text.strip_prefix(ENV_MARKER) else {
                return Err(ConfigError::InvalidScalar {
                    path: path.to_owned(),
                    value: false,
                });
            };
            let name = reference.to_owned();
            let resolved = resolve_string(text, path, lookup)?;
            Ok(betterlite_env::flag(&name, &resolved)?.unwrap_or(false))
        }
    }
}
