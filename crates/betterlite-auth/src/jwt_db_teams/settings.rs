use betterlite_config::sections::jwt_settings::groups::{RouteFields, TeamFields};

// The two litellm_jwtauth fields these helpers read; B869 parses and validates them with the whole object.
#[derive(Clone, Debug)]
pub struct DbTeamSettings {
    pub team_id_upsert: bool,
    pub team_allowed_routes: Vec<String>,
}

impl DbTeamSettings {
    #[must_use]
    pub fn from_fields(teams: &TeamFields, routes: &RouteFields) -> Self {
        Self {
            team_id_upsert: teams.team_id_upsert,
            team_allowed_routes: routes.team_allowed_routes.clone(),
        }
    }
}
