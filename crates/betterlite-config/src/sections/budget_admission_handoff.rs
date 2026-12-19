mod tests;

use serde::Deserialize;
use serde::de::IgnoredAny;

use crate::loader::{ConfigError, EnvironmentLookup};
use crate::resolve::resolve_string;
use crate::sections::Section;
use crate::types::Config;

const DISABLE_RESERVATION_PATH: &str = "general_settings.disable_budget_reservation";

#[derive(Debug, Default, Deserialize)]
pub struct Raw {
    #[serde(default)]
    general_settings: RawGeneral,
}

#[derive(Debug, Default, Deserialize)]
struct RawGeneral {
    disable_budget_reservation: Option<RawSetting>,
}

// LiteLLM tests the flag with `is True`, so a string "true" and every other value leave it off
#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum RawSetting {
    Boolean(bool),
    Text(String),
    Other(IgnoredAny),
}

// the one flag this section owns; the other two stay with the sections that already type them
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Settings {
    pub disable_budget_reservation: bool,
}

// A bool in the reservation flags; the newtype keeps clippy's struct_excessive_bools off the three-flag record
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct HandoffFlag(pub bool);

// every general_settings flag the reservation reads, including the two the other sections own
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Flags {
    pub disable_budget_reservation: HandoffFlag,
    pub apply_user_budget_to_team_keys: HandoffFlag,
    pub fail_closed_budget_enforcement: HandoffFlag,
}

// the handoff's settings, combined from the sections that own the three flags
#[must_use]
pub const fn flags(config: &Config) -> Flags {
    Flags {
        disable_budget_reservation: HandoffFlag(
            config
                .sections
                .budget_admission_handoff
                .disable_budget_reservation,
        ),
        apply_user_budget_to_team_keys: HandoffFlag(
            config
                .sections
                .auth_common_checks
                .apply_user_budget_to_team_keys,
        ),
        fail_closed_budget_enforcement: HandoffFlag(
            config.sections.current_spend.fail_closed_budget_enforcement,
        ),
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
