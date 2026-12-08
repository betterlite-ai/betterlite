use async_trait::async_trait;

use crate::organization_members::service::{MemberAccess, MemberAccessError, MemberCaller};

use super::memory::{MemoryMemberStore, lock};

// _verify_org_access against the same tables: an admin view passes, everyone else needs org_admin
#[async_trait]
impl MemberAccess for MemoryMemberStore {
    async fn verify(
        &self,
        organization_id: &str,
        caller: &MemberCaller,
    ) -> Result<(), MemberAccessError> {
        if caller.admin_view {
            return Ok(());
        }
        let Some(user_id) = caller.user_id.as_deref() else {
            return Err(MemberAccessError::Denied);
        };
        let tables = lock(&self.tables);
        if !tables.users.iter().any(|user| user.user_id == user_id) {
            return Err(MemberAccessError::Denied);
        }
        let member = tables.memberships.iter().any(|row| {
            row.user_id == user_id
                && row.organization_id == organization_id
                && row.user_role.as_deref() == Some("org_admin")
        });
        drop(tables);
        if member {
            Ok(())
        } else {
            Err(MemberAccessError::Denied)
        }
    }
}
