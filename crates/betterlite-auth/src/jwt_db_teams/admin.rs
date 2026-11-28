use std::collections::BTreeMap;

use betterlite_db::team_rows::team::LiteLLMTeamTable;

use crate::auth_team_lookup::lookup::{TeamLookup, TeamRequest, TeamSource};
use crate::auth_team_lookup::team::get_team_object;
use crate::jwt_team_selection::header::team_header_value;
use crate::route_match::classifier::is_llm_api_route;
use crate::route_match::templates::RouteValue;

use super::settings::DbTeamSettings;

// What admin attachment found: the header's own value, which is also the id it was looked up by.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AttachedTeam {
    pub team_id: String,
    pub team: LiteLLMTeamTable,
}

// _attach_team_from_header_for_admin: only an LLM API route honours the header, and any lookup failure keeps admin access.
pub async fn attach_team_from_header_for_admin(
    route: &str,
    headers: Option<&BTreeMap<String, String>>,
    team_id_upsert: Option<bool>,
    lookup: &TeamLookup,
    settings: &DbTeamSettings,
) -> Option<AttachedTeam> {
    // LiteLLM tests the value for truthiness, so an empty header attaches nothing
    let header_team_id = team_header_value(headers).filter(|value| !value.is_empty())?;
    if !is_llm_api_route(&RouteValue::Text(route)) {
        return None;
    }
    let request = TeamRequest {
        team_id: &header_team_id,
        source: TeamSource::CacheThenDatabase,
        team_id_upsert: team_id_upsert.unwrap_or(settings.team_id_upsert),
    };
    match get_team_object(lookup, request).await {
        Ok(team) => Some(AttachedTeam {
            team_id: header_team_id,
            team: team.team,
        }),
        Err(error) => {
            tracing::warn!(
                header_team_id = header_team_id.as_str(),
                route,
                error = %error,
                "admin x-litellm-team-id could not be resolved; proceeding with admin access, team context NOT attached"
            );
            None
        }
    }
}
