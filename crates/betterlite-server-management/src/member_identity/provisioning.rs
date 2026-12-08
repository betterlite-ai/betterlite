use std::collections::BTreeSet;

use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_auth::user_roles::UserRole;
use betterlite_db::team_rows::member::Member;
use betterlite_server_base::team_access::caller::TeamCaller;

use crate::member_identity::error::MemberIdentityError;
use crate::member_identity::tables::MemberIdentityTables;

pub const MAX_REPORTED_UNKNOWN_USER_IDS: usize = 10;

// _resolve_existing_member_user_ids: one query for every non-null supplied id, never one per member.
pub async fn existing_member_user_ids(
    members: &[Member],
    tables: &dyn MemberIdentityTables,
) -> Result<BTreeSet<String>, MemberIdentityError> {
    let requested: BTreeSet<&str> = members
        .iter()
        .filter_map(|member| member.base.user_id.as_deref())
        .collect();
    if requested.is_empty() {
        return Ok(BTreeSet::new());
    }
    let user_ids: Vec<String> = requested
        .iter()
        .map(|user_id| (*user_id).to_owned())
        .collect();
    Ok(tables
        .users_by_ids(&user_ids)
        .await?
        .into_iter()
        .map(|user| user.user_id)
        .collect())
}

// _pre_existing_user_ids: the resolved rows plus the ids population filled in from a matched email.
#[must_use]
pub fn pre_existing_user_ids(
    members: &[Member],
    caller_supplied_user_ids: &BTreeSet<String>,
    existing_user_ids: &BTreeSet<String>,
) -> BTreeSet<String> {
    let mut pre_existing = existing_user_ids.clone();
    for member in members {
        if let Some(user_id) = &member.base.user_id
            && !caller_supplied_user_ids.contains(user_id)
        {
            pre_existing.insert(user_id.clone());
        }
    }
    pre_existing
}

// _validate_member_user_id_provisioning: only a proxy admin may choose a user_id that has no row yet.
pub fn check_member_provisioning(
    members: &[Member],
    existing_user_ids: &BTreeSet<String>,
    caller: &UserAPIKeyAuth,
) -> Result<(), MemberIdentityError> {
    let caller_view = TeamCaller::try_from(caller)?;
    if caller_view.user_role == Some(UserRole::ProxyAdmin) {
        return Ok(());
    }
    let unknown: Vec<&str> = members
        .iter()
        .filter_map(|member| member.base.user_id.as_deref())
        .filter(|user_id| !existing_user_ids.contains(*user_id))
        .collect();
    if unknown.is_empty() {
        return Ok(());
    }
    let listed = unknown
        .iter()
        .take(MAX_REPORTED_UNKNOWN_USER_IDS)
        .copied()
        .collect::<Vec<_>>()
        .join(", ");
    let remaining = unknown.len().saturating_sub(MAX_REPORTED_UNKNOWN_USER_IDS);
    let suffix = if remaining > 0 {
        format!(" and {remaining} more")
    } else {
        String::new()
    };
    Err(MemberIdentityError::ProvisioningForbidden {
        detail: format!(
            "Only proxy admins can add a user_id that does not exist yet: {listed}{suffix}. Add the member by user_email to invite a new user, or ask a proxy admin to create the user first."
        ),
    })
}
