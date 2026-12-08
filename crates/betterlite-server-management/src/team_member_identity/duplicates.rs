use std::collections::BTreeMap;
use std::iter::repeat_n;
use std::slice::from_ref;

use betterlite_db::team_rows::member::Member;
use betterlite_error::proxy_error_types::ProxyErrorTypes;
use betterlite_error::proxy_exception::{ExceptionCode, ProxyException, ProxyExceptionInit};

use crate::member_request_contracts::members::OneOrMany;
use crate::team_member_identity::error::TeamMemberIdentityError;

// what the duplicate check leaves the route: no match, or the info line for a partial overlap
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DuplicateMembers {
    None,
    Logged,
}

// ast-grep-ignore: no-long-names - LiteLLM's function name, so every route task that calls it reads the same as its Python
pub fn team_member_add_duplication_check(
    member: &OneOrMany<Member>,
    existing_members: &[Member],
) -> Result<DuplicateMembers, TeamMemberIdentityError> {
    let request_members: &[Member] = match member {
        OneOrMany::One(single) => from_ref(single),
        OneOrMany::Many(many) => many,
    };
    let duplicates = collect_duplicates(request_members, existing_members);
    if let Some(error) = duplication_error(member, &duplicates, existing_members) {
        return Err(error);
    }
    if duplicates.is_empty() {
        return Ok(DuplicateMembers::None);
    }
    tracing::info!(
        existing_members = %roster_text(existing_members),
        duplicate_members = %roster_text(&duplicates),
        "Some users are already in team"
    );
    Ok(DuplicateMembers::Logged)
}

// each matching field appends the member once, so a member matching both id and email counts twice
fn collect_duplicates(request_members: &[Member], existing_members: &[Member]) -> Vec<Member> {
    let mut duplicates: Vec<Member> = Vec::new();
    for request_member in request_members {
        let by_id = request_member.base.user_id.as_deref().map_or(0, |user_id| {
            existing_members
                .iter()
                .filter(|existing| existing.base.user_id.as_deref() == Some(user_id))
                .count()
        });
        let by_email = request_member
            .base
            .user_email
            .as_deref()
            .map_or(0, |user_email| {
                existing_members
                    .iter()
                    .filter(|existing| existing.base.user_email.as_deref() == Some(user_email))
                    .count()
            });
        duplicates.extend(repeat_n(
            request_member.clone(),
            by_id.saturating_add(by_email),
        ));
    }
    duplicates
}

fn duplication_error(
    member: &OneOrMany<Member>,
    duplicates: &[Member],
    existing_members: &[Member],
) -> Option<TeamMemberIdentityError> {
    match member {
        OneOrMany::Many(many) => {
            if duplicates.len() == many.len() {
                return Some(already_in_team(format!(
                    "All users are already in team. Existing members={}",
                    roster_text(existing_members)
                )));
            }
            None
        }
        OneOrMany::One(single) => {
            if duplicates.len() == 1 {
                return Some(already_in_team(format!(
                    "User already in team. Member: user_id={:?}, user_email={:?}. Existing members={}",
                    single.base.user_id,
                    single.base.user_email,
                    roster_text(existing_members)
                )));
            }
            None
        }
    }
}

fn already_in_team(message: String) -> TeamMemberIdentityError {
    TeamMemberIdentityError::AlreadyInTeam(Box::new(ProxyException::new(ProxyExceptionInit {
        message,
        error_type: ProxyErrorTypes::TeamMemberAlreadyInTeam.to_string(),
        param: Some("member".to_owned()),
        code: ExceptionCode::Text("400".to_owned()),
        headers: BTreeMap::new(),
        openai_code: None,
        provider_specific_fields: BTreeMap::new(),
    })))
}

fn roster_text(members: &[Member]) -> String {
    let texts: Vec<String> = members
        .iter()
        .map(|member| {
            format!(
                "(user_id={:?}, user_email={:?}, role={:?})",
                member.base.user_id, member.base.user_email, member.role
            )
        })
        .collect();
    format!("[{}]", texts.join(", "))
}
