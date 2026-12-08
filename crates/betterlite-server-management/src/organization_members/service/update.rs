use betterlite_db::budget_permission_rows::OrganizationMembership;
use rust_decimal::Decimal;
use uuid::Uuid;

use crate::member_request_contracts::members::OrganizationMemberUpdateRequest; // ast-grep-ignore: no-long-names - the LiteLLM update request type carries the identity fields
use crate::organization_members::error::MemberError;
use crate::organization_members::service::{
    BudgetWriteMode, MemberBudgetWrite, MemberCaller, UpdateContext, resolve_identity,
    verify_access,
};
use crate::organization_members::store::{MembershipField, OrganizationMemberStore};

// organization_member_update: access, org, membership, the global-admin guard, then role and budget
pub async fn update_members(
    context: &UpdateContext<'_>,
    request: &OrganizationMemberUpdateRequest, // ast-grep-ignore: no-long-names - the LiteLLM update request type carries the identity fields
) -> Result<OrganizationMembership, MemberError> {
    let Some(store) = context.store else {
        return Err(MemberError::DatabaseNotConnected);
    };
    let organization_id = &request.base.organization_id;
    verify_access(context.access, organization_id, context.caller).await?;
    if !store.organization_exists(organization_id).await? {
        return Err(MemberError::OrganizationNotFound(organization_id.clone()));
    }
    let user_id = resolve_identity(store, &request.base).await?;
    let existing = lookup_membership(store, &user_id, organization_id).await?;
    protect_global_admin(store, &user_id, context.caller).await?;
    if let Some(role) = request.role {
        store
            .update_membership(
                &user_id,
                organization_id,
                MembershipField::Role,
                &role.to_string(),
            )
            .await?;
    }
    if let Some(max_budget) = request.max_budget_in_organization {
        let target = BudgetTarget {
            budget: context.budget,
            store,
            user_id: &user_id,
            organization_id,
        };
        write_budget(target, &existing, max_budget).await?;
    }
    let final_row = store
        .find_membership(&user_id, organization_id, true)
        .await?;
    final_row.ok_or_else(|| MemberError::FinalMemberMissing {
        user_id,
        organization_id: organization_id.clone(),
    })
}

async fn lookup_membership(
    store: &dyn OrganizationMemberStore,
    user_id: &str,
    organization_id: &str,
) -> Result<OrganizationMembership, MemberError> {
    let found = store
        .find_membership(user_id, organization_id, false)
        .await
        .map_err(|error| MemberError::MembershipLookup {
            user_id: user_id.to_owned(),
            organization_id: organization_id.to_owned(),
            source: error.to_string(),
        })?;
    found.ok_or_else(|| MemberError::MemberMissing(user_id.to_owned()))
}

async fn protect_global_admin(
    store: &dyn OrganizationMemberStore,
    user_id: &str,
    caller: &MemberCaller,
) -> Result<(), MemberError> {
    let role = store.user_role(user_id).await?;
    let protected = matches!(role.as_deref(), Some("proxy_admin" | "proxy_admin_viewer"));
    // LiteLLM compares the caller's role text, so the viewer role does not pass either
    if protected && caller.user_role.as_deref() != Some("proxy_admin") {
        return Err(MemberError::GlobalAdminProtected);
    }
    Ok(())
}

struct BudgetTarget<'target> {
    budget: &'target dyn MemberBudgetWrite,
    store: &'target dyn OrganizationMemberStore,
    user_id: &'target str,
    organization_id: &'target str,
}

async fn write_budget(
    target: BudgetTarget<'_>,
    existing: &OrganizationMembership,
    max_budget: Decimal,
) -> Result<(), MemberError> {
    let (budget_id, is_new) = match existing.budget_id.as_deref() {
        Some(budget_id) => (budget_id.to_owned(), false),
        None => (Uuid::new_v4().to_string(), true),
    };
    let mode = if is_new {
        BudgetWriteMode::Create
    } else {
        BudgetWriteMode::Update
    };
    target.budget.write(mode, &budget_id, max_budget).await?;
    target
        .store
        .update_membership(
            target.user_id,
            target.organization_id,
            MembershipField::Budget,
            &budget_id,
        )
        .await?;
    Ok(())
}
