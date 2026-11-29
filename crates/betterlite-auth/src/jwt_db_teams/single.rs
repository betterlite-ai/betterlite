use crate::auth_team_lookup::lookup::{TeamLookup, TeamRequest, TeamSource};
use crate::auth_team_lookup::team::get_team_object;
use crate::membership_load::MembershipLookup;

use super::ResolvedTeam;
use super::error::DbTeamsError;
use super::membership::load_membership;

// _resolve_single_team_fallback: exactly one stored team, loaded, and its member row when a user id is set.
pub async fn resolve_single_team_fallback(
    user_teams: &[String],
    user_id: Option<&str>,
    team_id_upsert: Option<bool>,
    lookup: &TeamLookup,
    memberships: &MembershipLookup,
) -> Result<ResolvedTeam, DbTeamsError> {
    let [team_id] = user_teams else {
        return Ok(ResolvedTeam::default());
    };
    let request = TeamRequest {
        team_id,
        source: TeamSource::CacheThenDatabase,
        // LiteLLM passes the argument straight to the lookup, where a null value is falsey and never upserts
        team_id_upsert: team_id_upsert.unwrap_or(false),
    };
    let team = match get_team_object(lookup, request).await {
        Ok(team) => team,
        Err(error) if error.http().is_some() => {
            tracing::debug!(
                team_id = team_id.as_str(),
                error = %error,
                "JWT single-team fallback: team could not be loaded, skipping"
            );
            return Ok(ResolvedTeam::default());
        }
        Err(error) => return Err(DbTeamsError::Lookup(Box::new(error))),
    };
    let membership = load_membership(user_id, team_id, memberships).await?;
    Ok(ResolvedTeam {
        team_id: Some(team_id.clone()),
        team: Some(team.team),
        membership,
    })
}
