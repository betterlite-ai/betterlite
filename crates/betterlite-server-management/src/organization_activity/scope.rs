use std::collections::BTreeMap;
use std::future::Future;

use super::error::OrganizationActivityError;

// LitellmUserRoles.ORG_ADMIN.value, the role a membership needs to count as administered
pub const ORG_ADMIN_ROLE: &str = "org_admin";
// the column get_daily_activity filters and groups the organization spend table by
pub const ORGANIZATION_ID_FIELD: &str = "organization_id";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OrganizationMembershipRow {
    pub organization_id: String,
    pub user_role: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OrganizationMetadataRow {
    pub organization_id: Option<String>,
    pub organization_alias: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OrganizationDailyActivityScope {
    pub organization_ids: Option<Vec<String>>,
    pub organization_metadata: BTreeMap<String, Option<String>>,
}

#[derive(Debug, Clone, Copy)]
pub struct OrganizationActivityCaller<'caller> {
    pub user_id: Option<&'caller str>,
    pub admin_view: bool,
}

// the two reads the scope needs: memberships by user, then the organization rows behind the ids
pub trait OrganizationActivityStore {
    fn memberships(
        &self,
        user_id: &str,
    ) -> impl Future<Output = Result<Vec<OrganizationMembershipRow>, OrganizationActivityError>> + Send;

    fn organizations(
        &self,
        organization_ids: Option<&[String]>,
    ) -> impl Future<Output = Result<Vec<OrganizationMetadataRow>, OrganizationActivityError>> + Send;
}

// resolve_organization_daily_activity_scope: admins read every organization, everyone else only
// the organizations their org_admin memberships name; an empty tuple stays an empty scope
pub async fn resolve_organization_daily_activity_scope<S>(
    store: &S,
    caller: OrganizationActivityCaller<'_>,
    organization_ids: Option<&[String]>,
) -> Result<OrganizationDailyActivityScope, OrganizationActivityError>
where
    S: OrganizationActivityStore + ?Sized,
{
    let memberships = if caller.admin_view {
        Vec::new()
    } else {
        user_memberships(store, caller.user_id).await?
    };
    let admin_organization_ids = org_admin_ids(&memberships);
    let resolved = resolved_ids(caller.admin_view, organization_ids, &admin_organization_ids)?;
    let rows = store.organizations(resolved.as_deref()).await?;
    Ok(OrganizationDailyActivityScope {
        organization_ids: resolved,
        organization_metadata: metadata(rows),
    })
}

// LiteLLM asks the membership table for the caller's user id only when the caller is not an admin viewer
async fn user_memberships<S>(
    store: &S,
    user_id: Option<&str>,
) -> Result<Vec<OrganizationMembershipRow>, OrganizationActivityError>
where
    S: OrganizationActivityStore + ?Sized,
{
    match user_id {
        Some(user_id) => store.memberships(user_id).await,
        None => Ok(Vec::new()),
    }
}

fn org_admin_ids(memberships: &[OrganizationMembershipRow]) -> Vec<String> {
    memberships
        .iter()
        .filter(|membership| membership.user_role.as_deref() == Some(ORG_ADMIN_ROLE))
        .map(|membership| membership.organization_id.clone())
        .collect()
}

// every explicit id must be administered before any row is read; otherwise an admin's explicit
// tuple or a non-admin's own admin memberships become the scope, and None stays unrestricted
fn resolved_ids(
    admin_view: bool,
    organization_ids: Option<&[String]>,
    admin_organization_ids: &[String],
) -> Result<Option<Vec<String>>, OrganizationActivityError> {
    if !admin_view && let Some(requested) = organization_ids {
        for organization_id in requested {
            if !admin_organization_ids.contains(organization_id) {
                return Err(OrganizationActivityError::Forbidden {
                    organization_id: organization_id.clone(),
                });
            }
        }
    }
    Ok(if admin_view || organization_ids.is_some() {
        organization_ids.map(<[String]>::to_vec)
    } else {
        Some(admin_organization_ids.to_vec())
    })
}

fn metadata(rows: Vec<OrganizationMetadataRow>) -> BTreeMap<String, Option<String>> {
    let mut organization_metadata = BTreeMap::new();
    for row in rows {
        if let Some(organization_id) = row.organization_id {
            organization_metadata.insert(organization_id, row.organization_alias);
        }
    }
    organization_metadata
}
