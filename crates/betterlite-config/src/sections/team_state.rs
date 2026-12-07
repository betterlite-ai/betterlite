#[path = "team_state/tests.rs"]
mod tests;

use serde::Deserialize;

use crate::loader::{ConfigError, EnvironmentLookup};
use crate::sections::Section;
use crate::sections::auth_user_lookup;
use crate::sections::team_limits;

// reuse auth_user_lookup's view for list_available_teams; transparent keeps serde_ignored reporting unknown keys
#[derive(Debug, Default, Deserialize)]
#[serde(transparent)]
pub struct Raw {
    users: auth_user_lookup::Raw,
}

// the setting as list_available_teams reads it: absent, a list, or a value that is not a list of strings
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum AvailableTeams {
    #[default]
    Absent,
    Configured(Vec<String>),
    Invalid(String),
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Settings {
    pub available_teams: AvailableTeams,
}

impl Section for Raw {
    type Settings = Settings;

    fn convert<L>(self, lookup: &L) -> Result<Settings, ConfigError>
    where
        L: EnvironmentLookup,
    {
        let users = self.users.convert(lookup)?;
        let available_teams =
            match team_limits::available_teams(users.default_internal_user_params.as_ref()) {
                Ok(Some(teams)) => AvailableTeams::Configured(teams),
                Ok(None) => AvailableTeams::Absent,
                // team_limits reads the record when it is used, so the loader keeps the read error for the route
                Err(error) => AvailableTeams::Invalid(error.to_string()),
            };
        Ok(Settings { available_teams })
    }
}
