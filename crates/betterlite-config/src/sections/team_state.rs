#[path = "team_state/tests.rs"]
mod tests;

use serde::Deserialize;

use crate::loader::{ConfigError, EnvironmentLookup};
use crate::sections::Section;
use crate::sections::auth_user_lookup;
use crate::sections::team_limits;

// team_endpoints.py's list_available_teams reads litellm_settings.default_internal_user_params.available_teams,
// which auth_user_lookup already resolves into a typed record; this section keeps only the key its route reads.
#[derive(Debug, Default, Deserialize)]
pub struct Raw {
    #[serde(flatten)]
    users: auth_user_lookup::Raw,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Settings {
    pub available_teams: Option<Vec<String>>,
}

impl Section for Raw {
    type Settings = Settings;

    fn convert<L>(self, lookup: &L) -> Result<Settings, ConfigError>
    where
        L: EnvironmentLookup,
    {
        let users = self.users.convert(lookup)?;
        let available_teams =
            team_limits::available_teams(users.default_internal_user_params.as_ref())?;
        Ok(Settings { available_teams })
    }
}
