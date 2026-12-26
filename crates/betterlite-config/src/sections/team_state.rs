#[path = "team_state/tests.rs"]
mod tests;

use serde::Deserialize;
use thiserror::Error;

use crate::loader::{ConfigError, EnvironmentLookup};
use crate::sections::Section;
use crate::sections::auth_user_lookup;
use crate::sections::auth_user_lookup::DefaultUserParams;
use crate::sections::team_limits::{self, AVAILABLE_TEAMS_PATH};

// reuse auth_user_lookup's view for list_available_teams; transparent keeps serde_ignored reporting unknown keys
#[derive(Debug, Default, Deserialize)]
#[serde(transparent)]
pub struct Raw {
    users: auth_user_lookup::Raw,
}

// The malformed setting as list_available_teams reports it: team_limits names the field, and the route keeps the typed cause
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum AvailableTeamsDefect {
    #[error("{} must be a list of strings", AVAILABLE_TEAMS_PATH)]
    NotAListOfStrings,
}

// the setting as list_available_teams reads it: absent, a list, or the typed cause it could not read
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum AvailableTeams {
    #[default]
    Absent,
    Configured(Vec<String>),
    Invalid(AvailableTeamsDefect),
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
        Ok(Settings {
            available_teams: available_teams(users.default_internal_user_params.as_ref()),
        })
    }
}

// the view of default_internal_user_params list_available_teams reads, from the config file or a stored litellm_settings row
#[must_use]
pub fn available_teams(params: Option<&DefaultUserParams>) -> AvailableTeams {
    match team_limits::available_teams(params) {
        Ok(Some(teams)) => AvailableTeams::Configured(teams),
        Ok(None) => AvailableTeams::Absent,
        // team_limits reads the record when it is used, so the loader keeps the typed cause for the route
        Err(_) => AvailableTeams::Invalid(AvailableTeamsDefect::NotAListOfStrings),
    }
}
