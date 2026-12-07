use axum::http::StatusCode;
use betterlite_db::team_rows::member::{Member, MemberRole};
use betterlite_db::team_rows::membership::{Counter, LiteLLMTeamMembership};
use betterlite_db::team_rows::team::LiteLLMTeamTable;
use rust_decimal::Decimal;

use crate::team_request_contracts::membership::TeamMemberInfoResponse;
use crate::team_state::error::{self, TeamStateError};
use crate::team_state::ports::MemberMeReads;

pub struct MemberMeRequest<'request> {
    pub team_id: &'request str,
    pub caller_user_id: Option<&'request str>,
    pub caller_user_email: Option<&'request str>,
}

// team_endpoints.py team_member_me: database, caller identity, team lookup, roster match, then the two loads
pub async fn member_me<Reads>(
    reads: &Reads,
    request: MemberMeRequest<'_>,
) -> Result<TeamMemberInfoResponse, TeamStateError>
where
    Reads: MemberMeReads + ?Sized,
{
    if !reads.connected() {
        return Err(TeamStateError::detail_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            error::DB_NOT_CONNECTED_MEMBERS_ME.to_owned(),
        ));
    }
    let Some(user_id) = request.caller_user_id else {
        return Err(TeamStateError::detail_error(
            StatusCode::BAD_REQUEST,
            error::NO_USER_ID.to_owned(),
        ));
    };
    let team = match reads.team(request.team_id).await {
        Ok(Some(team)) => team.team,
        Ok(None) => return Err(missing_team(request.team_id)),
        Err(source) => {
            // get_team_object relabels every team read failure as this same 404 detail
            tracing::error!(error = ?source, "the team read failed");
            return Err(missing_team(request.team_id));
        }
    };
    let Some(member) = find_member(&team, user_id, request.caller_user_email) else {
        return Err(missing_member(user_id, request.team_id));
    };
    let role = match member.role {
        MemberRole::Admin => "admin",
        MemberRole::User => "user",
    }
    .to_owned();
    let membership = reads.membership(user_id, request.team_id).await?;
    let user = reads.user(user_id).await?;
    Ok(TeamMemberInfoResponse {
        membership: membership.unwrap_or_else(|| default_membership(user_id, request.team_id)),
        role: Some(role),
        user_email: user.and_then(|row| row.user_email),
        team_alias: team.fields.base.team_alias,
    })
}

// the roster match: the caller's user_id, or an email the caller's own key carries
fn find_member<'team>(
    team: &'team LiteLLMTeamTable,
    user_id: &str,
    caller_email: Option<&str>,
) -> Option<&'team Member> {
    team.fields.base.members_with_roles.iter().find(|member| {
        let by_id = member.base.user_id.as_deref() == Some(user_id);
        // an email match needs the caller's email too; a stored null email is not a match
        let by_email =
            caller_email.is_some_and(|email| member.base.user_email.as_deref() == Some(email));
        by_id || by_email
    })
}

// get_team_object's 404 body when the team row is absent or the read fails
fn missing_team(team_id: &str) -> TeamStateError {
    TeamStateError::detail_error(
        StatusCode::NOT_FOUND,
        format!("Team doesn't exist in db. Team={team_id}. Create team via `/team/new` call."),
    )
}

// team_member_me's 404 body when the caller is not on the roster
fn missing_member(user_id: &str, team_id: &str) -> TeamStateError {
    TeamStateError::detail_error(
        StatusCode::NOT_FOUND,
        format!("User user_id={user_id} is not a member of team_id={team_id}."),
    )
}

// a roster member with no membership row returns the route's literal 0.0 counters
fn default_membership(user_id: &str, team_id: &str) -> LiteLLMTeamMembership {
    let zero = Decimal::new(0, 1);
    LiteLLMTeamMembership {
        user_id: user_id.to_owned(),
        team_id: team_id.to_owned(),
        budget_id: None,
        spend: Counter(Some(zero)),
        total_spend: Counter(Some(zero)),
        litellm_budget_table: None,
    }
}
