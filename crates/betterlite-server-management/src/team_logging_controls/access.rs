use std::sync::Arc;

use async_trait::async_trait;
use betterlite_auth::auth_user_lookup::lookup::UserLookup;
use betterlite_server_base::team_access::access::{OrgRoles, TeamAccess};
use betterlite_server_base::team_access::error::TeamAccessError;

// the organization read a TeamAccess falls back to when no user lookup is wired; the store is absent then too
pub struct NoOrgRoles;

#[async_trait]
impl OrgRoles for NoOrgRoles {
    async fn is_org_admin(
        &self,
        _user_id: &str,
        _organization_id: &str,
    ) -> Result<bool, TeamAccessError> {
        Ok(false)
    }
}

#[must_use]
pub fn team_access(user_lookup: Option<Arc<UserLookup>>) -> TeamAccess {
    match user_lookup {
        Some(lookup) => TeamAccess::from(lookup),
        None => TeamAccess {
            org_roles: Arc::new(NoOrgRoles),
        },
    }
}
