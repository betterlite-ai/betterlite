use betterlite_db::team_rows::member::Member;

use crate::member_request_contracts::members::OneOrMany;
use crate::team_member_identity::error::TeamMemberIdentityError;

// team_call_validation_checks: the database, the team id and the member are the three things the route needs before it reads anything (LiteLLM's premium admin check is B807's declared deviation)
pub const fn team_call_validation_checks(
    connected: bool,
    team_id: Option<&str>,
    member: Option<&OneOrMany<Member>>,
) -> Result<(), TeamMemberIdentityError> {
    if !connected {
        return Err(TeamMemberIdentityError::NoDbConnected);
    }
    if team_id.is_none() {
        return Err(TeamMemberIdentityError::MissingTeamId);
    }
    if member.is_none() {
        return Err(TeamMemberIdentityError::MissingMember);
    }
    Ok(())
}
