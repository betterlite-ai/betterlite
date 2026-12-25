use betterlite_db::identity_rows::user::LiteLLMUserTable;
use betterlite_db::team_rows::member::{Member, MemberBase};

use crate::member_request_contracts::members::{OneOrMany, TeamMemberAddRequest};

// LiteLLM's requested_members: one member or a list, kept in request order.
#[must_use]
pub fn requested_members(request: &TeamMemberAddRequest) -> Vec<&Member> {
    match &request.member {
        OneOrMany::One(member) => vec![member],
        OneOrMany::Many(members) => members.iter().collect(),
    }
}

// _resolve_member_identity: a value the caller supplied is never overwritten; an empty one counts as missing.
#[must_use]
pub fn resolve_member_identity(member: &Member, updated_users: &[LiteLLMUserTable]) -> Member {
    let resolved_user_id = match member.base.user_id.as_deref() {
        Some(user_id) if !user_id.is_empty() => Some(user_id.to_owned()),
        Some(_) | None => member.base.user_email.as_deref().and_then(|email| {
            updated_users
                .iter()
                .find(|user| user.user_email.as_deref() == Some(email))
                .map(|user| user.user_id.clone())
        }),
    };
    let resolved_user_email = match member.base.user_email.as_deref() {
        Some(email) if !email.is_empty() => Some(email.to_owned()),
        Some(_) | None => resolved_user_id.as_deref().and_then(|user_id| {
            updated_users
                .iter()
                .find(|user| user.user_id == *user_id && user.user_email.is_some())
                .and_then(|user| user.user_email.clone())
        }),
    };
    Member {
        base: MemberBase {
            user_id: resolved_user_id,
            user_email: resolved_user_email,
        },
        role: member.role.clone(),
    }
}

// _member_already_in_team: roster duplicate detection compares exact strings, never case-folded.
#[must_use]
pub fn member_already_in_team(member: &Member, roster: &[Member]) -> bool {
    roster.iter().any(|existing| {
        member
            .base
            .user_id
            .as_ref()
            .is_some_and(|user_id| existing.base.user_id.as_ref() == Some(user_id))
            || member
                .base
                .user_email
                .as_ref()
                .is_some_and(|email| existing.base.user_email.as_ref() == Some(email))
    })
}
