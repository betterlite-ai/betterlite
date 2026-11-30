mod tests;

use serde::Deserialize;
use serde::de::IgnoredAny;

use crate::loader::{ConfigError, EnvironmentLookup};
use crate::resolve::resolve_string;
use crate::sections::Section;
use crate::types::Config;

const DISABLE_RESERVATION_PATH: &str = "general_settings.disable_budget_reservation";
const APPLY_TO_TEAM_KEYS_PATH: &str = "general_settings.apply_user_budget_to_team_keys";

#[derive(Debug, Default, Deserialize)]
pub struct Raw {
    #[serde(default)]
    general_settings: RawGeneral,
}

#[derive(Debug, Default, Deserialize)]
struct RawGeneral {
    disable_budget_reservation: Option<RawSetting>,
    apply_user_budget_to_team_keys: Option<RawSetting>,
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum RawSetting {
    Boolean(bool),
    Text(String),
    Other(IgnoredAny),
}

// the two general_settings flags _reserve_budget_after_common_checks reads with `is True`
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Settings {
    pub disable_budget_reservation: bool,
    pub apply_user_budget_to_team_keys: bool,
}

// every general_settings flag the reservation reads, including the one current_spend owns
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Flags {
    pub disable_budget_reservation: bool,
    pub apply_user_budget_to_team_keys: bool,
    pub fail_closed_budget_enforcement: bool,
}

// the handoff's settings, combined from the two sections that own the three flags
#[must_use]
pub fn flags(config: &Config) -> Flags {
    Flags {
        disable_budget_reservation: config
            .sections
            .budget_admission_handoff
            .disable_budget_reservation,
        apply_user_budget_to_team_keys: config
            .sections
            .budget_admission_handoff
            .apply_user_budget_to_team_keys,
        fail_closed_budget_enforcement: config
            .sections
            .current_spend
            .fail_closed_budget_enforcement,
    }
}

impl Section for Raw {
    type Settings = Settings;

    fn convert<L>(self, lookup: &L) -> Result<Self::Settings, ConfigError>
    where
        L: EnvironmentLookup,
    {
        Ok(Settings {
            disable_budget_reservation: strict_flag(
                self.general_settings.disable_budget_reservation,
                DISABLE_RESERVATION_PATH,
                lookup,
            )?,
            apply_user_budget_to_team_keys: strict_flag(
                self.general_settings.apply_user_budget_to_team_keys,
                APPLY_TO_TEAM_KEYS_PATH,
                lookup,
            )?,
        })
    }
}

// LiteLLM tests `is True`, so a literal string never turns the flag on; an os.environ/ reference is read as the flag it names.
fn strict_flag<L>(value: Option<RawSetting>, path: &str, lookup: &L) -> Result<bool, ConfigError>
where
    L: EnvironmentLookup,
{
    match value {
        None | Some(RawSetting::Other(_)) => Ok(false),
        Some(RawSetting::Boolean(enabled)) => Ok(enabled),
        Some(RawSetting::Text(text)) => {
            let variable = text.strip_prefix("os.environ/").map(str::to_owned);
            let resolved = resolve_string(text, path, lookup)?;
            let Some(name) = variable else {
                return Ok(false);
            };
            Ok(betterlite_env::flag(&name, &resolved)?.unwrap_or(false))
        }
    }
}
