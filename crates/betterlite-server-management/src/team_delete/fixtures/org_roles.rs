use async_trait::async_trait;
use betterlite_server_base::team_access::access::OrgRoles;
use betterlite_server_base::team_access::error::TeamAccessError;

pub struct FakeOrgRoles {
    pub org_admin: bool,
}

#[async_trait]
impl OrgRoles for FakeOrgRoles {
    async fn is_org_admin(
        &self,
        _user_id: &str,
        _organization_id: &str,
    ) -> Result<bool, TeamAccessError> {
        Ok(self.org_admin)
    }
}
