use betterlite_db::team_rows::membership::LiteLLMTeamMembership;

use crate::jwt_team_selection::error::TeamSelectionError;
use crate::membership_load::MembershipLookup;

use super::error::DbTeamsError;

// get_team_membership: only a truthy user id reads the member row, and a failure propagates rather than dropping its limits.
pub(super) async fn load_membership(
    user_id: Option<&str>,
    team_id: &str,
    memberships: &MembershipLookup,
) -> Result<Option<LiteLLMTeamMembership>, DbTeamsError> {
    // LiteLLM's `if user_id:` skips the read for an empty id
    let Some(member) = user_id.filter(|value| !value.is_empty()) else {
        return Ok(None);
    };
    memberships
        .get_team_membership(Some(member), Some(team_id))
        .await
        .map_err(|error| DbTeamsError::Membership(Box::new(error)))
}

// _validate_header_team_in_db_membership: the provisional header team must be one of the user's stored ids.
pub fn validate_header_team_in_db_membership(
    team_id: &str,
    user_teams: &[String],
    header_value: &str,
) -> Result<(), TeamSelectionError> {
    if user_teams.iter().any(|stored| stored == team_id) {
        return Ok(());
    }
    Err(TeamSelectionError::HeaderTeamMembershipDenied {
        header_value: header_value.to_owned(),
    })
}
