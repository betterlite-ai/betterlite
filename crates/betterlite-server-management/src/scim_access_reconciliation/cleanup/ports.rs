use async_trait::async_trait;

use super::error::ScimReferenceError;

// InvitationLinkRepository, OrganizationMembershipRepository and TeamMembershipRepository delete_many, each filtered by user_id.
#[async_trait]
pub trait ScimUserReferences: Send + Sync {
    async fn delete_invitations(&self, user_id: &str) -> Result<(), ScimReferenceError>;

    async fn delete_organization_memberships(
        &self,
        user_id: &str,
    ) -> Result<(), ScimReferenceError>;

    async fn delete_team_memberships(&self, user_id: &str) -> Result<(), ScimReferenceError>;
}
