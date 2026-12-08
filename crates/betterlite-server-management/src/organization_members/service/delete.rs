use crate::member_request_contracts::members::OrganizationMemberDeleteRequest; // ast-grep-ignore: no-long-names - the LiteLLM delete request type carries the identity fields
use crate::organization_members::error::{MemberError, MemberStoreError};
use crate::organization_members::service::{DeleteContext, resolve_identity, verify_access};
use crate::organization_members::store::DeletedMembership;

// organization_member_delete: the composite membership row is the only thing removed
pub async fn delete_members(
    context: &DeleteContext<'_>,
    // ast-grep-ignore: no-long-names - the LiteLLM delete request type carries the identity fields
    request: &OrganizationMemberDeleteRequest,
) -> Result<DeletedMembership, MemberError> {
    let Some(store) = context.store else {
        return Err(MemberError::DatabaseNotConnected);
    };
    verify_access(context.access, &request.organization_id, context.caller).await?;
    let user_id = resolve_identity(store, request).await?;
    let deleted = store
        .delete_membership(&user_id, &request.organization_id)
        .await?
        .ok_or(MemberStoreError::MissingRow)?;
    Ok(deleted)
}
