use self::error::ScimCleanupError;
use self::ports::ScimUserReferences;

pub mod error;
pub mod ports;
pub mod postgres;

mod tests;

// _delete_rows_referencing_user: invitations first, then organization memberships, then team memberships, and a failed delete stops the ones after it.
pub async fn delete_rows_referencing_user(
    rows: &dyn ScimUserReferences,
    user_id: &str,
) -> Result<(), ScimCleanupError> {
    rows.delete_invitations(user_id)
        .await
        .map_err(ScimCleanupError::Invitations)?;
    rows.delete_organization_memberships(user_id)
        .await
        .map_err(ScimCleanupError::OrganizationMemberships)?;
    rows.delete_team_memberships(user_id)
        .await
        .map_err(ScimCleanupError::TeamMemberships)?;
    Ok(())
}
