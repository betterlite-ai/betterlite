use betterlite_auth::jwt_db_teams::settings::DbTeamSettings;
use betterlite_config::types::Config;

use crate::state::shared::Shared;

// the litellm_jwtauth values the DB-team helpers read, parsed once with the section
pub struct Slot {
    pub settings: DbTeamSettings,
}

impl Slot {
    #[must_use]
    pub fn new(config: &Config, _shared: &Shared) -> Self {
        let settings = &config.sections.jwt_settings;
        Self {
            settings: DbTeamSettings::from_fields(&settings.teams, &settings.routes),
        }
    }
}
