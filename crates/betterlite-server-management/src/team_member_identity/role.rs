use betterlite_db::postgres_store::session::DbSession;
use betterlite_db::team_rows::member::{Member, MemberBase, MemberRole};

use crate::access_group_sync::team::TEAM_ADVISORY_LOCK_SQL;
use crate::team_fields::tables::team_transaction;
use crate::team_member_add_service::roster::write_members_with_roles;
use crate::team_member_identity::error::TeamMemberIdentityError;

// _update_team_member_role: lock the team on the caller's transaction, reread the roster there, rewrite it and return (before, after).
pub async fn update_team_member_role(
    session: &DbSession<'_>,
    team_id: &str,
    user_id: &str,
    role: MemberRole,
    user_email: Option<&str>,
) -> Result<(Vec<Member>, Vec<Member>), TeamMemberIdentityError> {
    let tx = team_transaction(session);
    tx.execute_raw(TEAM_ADVISORY_LOCK_SQL, &[&team_id]).await?;
    let locked = tx.members_with_roles(team_id).await?;
    let change = role_change(team_id, user_id, &role, user_email, locked)?;
    let _record = write_members_with_roles(session, team_id, &change.1).await?;
    Ok(change)
}

// the roster rewrite itself: every entry with the user id takes the new role, the rest keeps its place
pub fn role_change(
    team_id: &str,
    user_id: &str,
    role: &MemberRole,
    user_email: Option<&str>,
    locked: Option<Vec<Member>>,
) -> Result<(Vec<Member>, Vec<Member>), TeamMemberIdentityError> {
    let Some(before) = locked else {
        return Err(TeamMemberIdentityError::TeamMissing {
            team_id: team_id.to_owned(),
        });
    };
    if before
        .iter()
        .all(|member| member.base.user_id.as_deref() != Some(user_id))
    {
        return Err(TeamMemberIdentityError::MemberMissing {
            team_id: team_id.to_owned(),
            user_id: user_id.to_owned(),
        });
    }
    let after: Vec<Member> = before
        .iter()
        .map(|member| rewritten(member, user_id, role, user_email))
        .collect();
    Ok((before, after))
}

fn rewritten(
    member: &Member,
    user_id: &str,
    role: &MemberRole,
    user_email: Option<&str>,
) -> Member {
    if member.base.user_id.as_deref() != Some(user_id) {
        return member.clone();
    }
    let email = user_email
        .filter(|email| !email.is_empty())
        .map(str::to_owned)
        .or_else(|| member.base.user_email.clone());
    Member {
        base: MemberBase {
            user_id: member.base.user_id.clone(),
            user_email: email,
        },
        role: role.clone(),
    }
}
