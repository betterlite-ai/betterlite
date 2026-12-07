use async_trait::async_trait;

// why a read is refused or cannot decide: the source's _verify_org_access raises 403, a failed lookup is a 500
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OrganizationAccessFailure {
    Denied,
    Unavailable,
}

// _verify_org_access, supplied by the organization access owner
#[async_trait]
pub trait OrgAccessCheck: Send + Sync {
    async fn verify(&self, organization_id: &str) -> Result<(), OrganizationAccessFailure>;
}
