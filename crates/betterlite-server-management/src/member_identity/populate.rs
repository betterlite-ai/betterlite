use betterlite_db::team_rows::member::Member;

use crate::member_identity::error::MemberIdentityError;
use crate::member_identity::tables::MemberIdentityTables;

// _validate_and_populate_member_user_info: reads never create a row, and a supplied pair must agree.
pub async fn populate_member_identity(
    member: &Member,
    tables: &dyn MemberIdentityTables,
) -> Result<Member, MemberIdentityError> {
    match (
        member.base.user_id.as_deref(),
        member.base.user_email.as_deref(),
    ) {
        (None, None) => Err(MemberIdentityError::MissingIdentity),
        (Some(user_id), Some(email)) => {
            verify_supplied_identity(member, user_id, email, tables).await
        }
        (None, Some(email)) => fill_user_id(member, email, tables).await,
        (Some(user_id), None) => fill_user_email(member, user_id, tables).await,
    }
}

async fn verify_supplied_identity(
    member: &Member,
    user_id: &str,
    email: &str,
    tables: &dyn MemberIdentityTables,
) -> Result<Member, MemberIdentityError> {
    let users = tables.users_by_email(email).await?;
    match users.as_slice() {
        [] => Ok(member.clone()),
        [user] if user.user_id == user_id => Ok(member.clone()),
        [_] => Err(MemberIdentityError::IdentityMismatch {
            email: email.to_owned(),
            user_id: user_id.to_owned(),
        }),
        _ => Err(MemberIdentityError::MultipleUsers {
            email: email.to_owned(),
        }),
    }
}

async fn fill_user_id(
    member: &Member,
    email: &str,
    tables: &dyn MemberIdentityTables,
) -> Result<Member, MemberIdentityError> {
    let Some(found) = tables.user_by_email_insensitive(email).await? else {
        return Ok(member.clone());
    };
    let users = tables.users_by_email(email).await?;
    if users.len() > 1 {
        return Err(MemberIdentityError::MultipleUsers {
            email: email.to_owned(),
        });
    }
    let mut populated = member.clone();
    populated.base.user_id = Some(found.user_id);
    Ok(populated)
}

async fn fill_user_email(
    member: &Member,
    user_id: &str,
    tables: &dyn MemberIdentityTables,
) -> Result<Member, MemberIdentityError> {
    let Some(found) = tables.user_by_id(user_id).await? else {
        return Ok(member.clone());
    };
    let mut populated = member.clone();
    populated.base.user_email = found.user_email;
    Ok(populated)
}
