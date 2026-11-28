use std::collections::{BTreeMap, BTreeSet};

use betterlite_auth::user_roles::UserRole;
use betterlite_db::identity_rows::user::LiteLLMUserTable;

use super::error::UserBatchError;
use super::rows::{OrganizationGrant, TeamMembershipRow};
use super::session::{OrgAdminFilter, UserBatchSession};
use crate::bulk_team_removal::caller::RemovalCaller;

pub const ORG_ADMIN_ROLE: &str = "org_admin";
pub const ONLY_ADMIN_DELETE_DETAIL: &str = "Only PROXY_ADMIN or ORG_ADMIN users may delete users.";

// _caller_admin_org_ids: a proxy admin and an unbound caller read no membership row
pub async fn caller_admin_org_ids(
    session: &dyn UserBatchSession,
    caller: &RemovalCaller,
) -> Result<BTreeSet<String>, UserBatchError> {
    if caller.user_role == Some(UserRole::ProxyAdmin) {
        return Ok(BTreeSet::new());
    }
    let Some(user_id) = caller.user_id.as_deref().filter(|value| !value.is_empty()) else {
        return Ok(BTreeSet::new());
    };
    let filter = OrgAdminFilter {
        user_id,
        user_role: ORG_ADMIN_ROLE,
    };
    let organization_ids = session.org_admin_org_ids(&filter).await?;
    Ok(organization_ids
        .into_iter()
        .filter(|value| !value.is_empty())
        .collect())
}

// _scope_error: an ORG_ADMIN may delete only users whose every organization is one it administers
#[must_use]
pub fn scope_error(
    user_id: &str,
    target_org_ids: &BTreeSet<String>,
    caller_admin_org_ids: &BTreeSet<String>,
) -> Option<String> {
    if !target_org_ids.is_empty() && target_org_ids.is_subset(caller_admin_org_ids) {
        return None;
    }
    Some(format!(
        "User {user_id} is not within your admin scope. Only PROXY_ADMIN may delete users outside your administered organizations."
    ))
}

pub struct Precheck {
    pub rows_by_id: BTreeMap<String, LiteLLMUserTable>,
    pub errors: BTreeMap<String, Option<String>>,
    pub candidates: Vec<LiteLLMUserTable>,
}

impl Precheck {
    pub async fn load(
        session: &dyn UserBatchSession,
        unique_ids: &[String],
        caller_is_proxy_admin: bool,
        caller_org_ids: &BTreeSet<String>,
    ) -> Result<Self, UserBatchError> {
        let rows = session.users_by_ids(unique_ids).await?;
        let rows_by_id: BTreeMap<String, LiteLLMUserTable> = rows
            .into_iter()
            .map(|row| (row.user_id.clone(), row))
            .collect();
        let target_memberships = if caller_is_proxy_admin {
            Vec::new()
        } else {
            session.target_org_memberships(unique_ids).await?
        };
        let mut errors = BTreeMap::new();
        for user_id in unique_ids {
            errors.insert(
                user_id.clone(),
                precheck_error(
                    user_id,
                    &rows_by_id,
                    caller_is_proxy_admin,
                    &target_memberships,
                    caller_org_ids,
                ),
            );
        }
        let candidates = unique_ids
            .iter()
            .filter(|user_id| errors.get(*user_id).is_some_and(Option::is_none))
            .filter_map(|user_id| rows_by_id.get(user_id).cloned())
            .collect();
        Ok(Self {
            rows_by_id,
            errors,
            candidates,
        })
    }
}

fn precheck_error(
    user_id: &str,
    rows_by_id: &BTreeMap<String, LiteLLMUserTable>,
    caller_is_proxy_admin: bool,
    target_memberships: &[OrganizationGrant],
    caller_org_ids: &BTreeSet<String>,
) -> Option<String> {
    if !rows_by_id.contains_key(user_id) {
        return Some(format!("User id={user_id} not found"));
    }
    if caller_is_proxy_admin {
        return None;
    }
    let org_ids: BTreeSet<String> = target_memberships
        .iter()
        .filter(|grant| grant.user_id.as_deref() == Some(user_id))
        .filter_map(|grant| grant.organization_id.as_deref())
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .collect();
    scope_error(user_id, &org_ids, caller_org_ids)
}

// teams_of: the user's `teams` array united with its team membership rows
#[must_use]
pub fn teams_of(
    candidates: &[LiteLLMUserTable],
    memberships: &[TeamMembershipRow],
) -> BTreeMap<String, BTreeSet<String>> {
    candidates
        .iter()
        .map(|user| {
            let mut teams: BTreeSet<String> = user.teams.iter().cloned().collect();
            teams.extend(
                memberships
                    .iter()
                    .filter(|membership| {
                        membership.user_id.as_deref() == Some(user.user_id.as_str())
                    })
                    .filter_map(|membership| membership.team_id.clone()),
            );
            (user.user_id.clone(), teams)
        })
        .collect()
}
