pub mod add;
pub mod delete;
pub mod update;

use async_trait::async_trait;
use betterlite_config::sections::auth_user_lookup::DefaultUserParams;
use betterlite_config::sections::member_row_write::Settings as MemberRowWriteSettings;
use betterlite_db::budget_permission_rows::OrganizationMembership;
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use rust_decimal::Decimal;
use serde::Serialize;

use crate::member_request_contracts::members::OrganizationMemberDeleteRequest;
use crate::organization_members::error::MemberError;
use crate::organization_members::store::OrganizationMemberStore;

// user_api_key_dict's role facts the three endpoints read; the role stays the stored string
pub struct MemberCaller {
    pub user_id: Option<String>,
    pub user_role: Option<String>,
    pub admin_view: bool,
}

#[derive(Debug, thiserror::Error)]
pub enum MemberAccessError {
    #[error("You do not have access to this organization")]
    Denied,
    #[error("the database is not connected")]
    DatabaseNotConnected,
    #[error("the organization access check failed")]
    Unavailable,
}

// _verify_org_access, behind a port because the betterlite port lives in the server crate
#[async_trait]
pub trait MemberAccess: Send + Sync {
    async fn verify(
        &self,
        organization_id: &str,
        caller: &MemberCaller,
    ) -> Result<(), MemberAccessError>;
}

// which of B829's two functions the membership update calls
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BudgetWriteMode {
    Create,
    Update,
}

// B829's new_budget/update_budget, behind a port because betterlite-server-spend depends on this crate
#[async_trait]
pub trait MemberBudgetWrite: Send + Sync {
    async fn write(
        &self,
        mode: BudgetWriteMode,
        budget_id: &str,
        max_budget: Decimal,
    ) -> Result<(), MemberError>;
}

// litellm.max_internal_user_budget, its duration and default_internal_user_params
pub struct MemberDefaults {
    pub settings: MemberRowWriteSettings,
    pub params: Option<DefaultUserParams>,
}

pub struct AddContext<'context> {
    pub store: Option<&'context dyn OrganizationMemberStore>,
    pub access: &'context dyn MemberAccess,
    pub caller: &'context MemberCaller,
    pub defaults: &'context MemberDefaults,
}

pub struct UpdateContext<'context> {
    pub store: Option<&'context dyn OrganizationMemberStore>,
    pub access: &'context dyn MemberAccess,
    pub caller: &'context MemberCaller,
    pub budget: &'context dyn MemberBudgetWrite,
}

pub struct DeleteContext<'context> {
    pub store: Option<&'context dyn OrganizationMemberStore>,
    pub access: &'context dyn MemberAccess,
    pub caller: &'context MemberCaller,
}

// the add handler's response body; the wrapper wants its success value serializable
#[derive(Serialize)]
pub struct AddedMembers {
    pub organization_id: String,
    pub users: Vec<LiteLLMUserTable>,
    pub memberships: Vec<OrganizationMembership>,
}

async fn verify_access(
    access: &dyn MemberAccess,
    organization_id: &str,
    caller: &MemberCaller,
) -> Result<(), MemberError> {
    match access.verify(organization_id, caller).await {
        Ok(()) => Ok(()),
        Err(MemberAccessError::Denied) => Err(MemberError::AccessDenied),
        Err(MemberAccessError::DatabaseNotConnected) => Err(MemberError::DatabaseNotConnected),
        Err(MemberAccessError::Unavailable) => Err(MemberError::AccessUnavailable),
    }
}

// find_member_if_email: a missing row, several rows and a lookup failure are all the same 400
async fn resolve_identity(
    store: &dyn OrganizationMemberStore,
    base: &OrganizationMemberDeleteRequest,
) -> Result<String, MemberError> {
    if let Some(user_id) = &base.user_id {
        return Ok(user_id.clone());
    }
    let Some(email) = &base.user_email else {
        return Err(MemberError::UserMissing {
            user_id: None,
            user_email: None,
        });
    };
    let rows = match store.find_users_by_email(email).await {
        Ok(rows) => rows,
        Err(_) => return Err(MemberError::EmailUserMissing(email.clone())),
    };
    let [user] = rows.as_slice() else {
        return Err(MemberError::EmailUserMissing(email.clone()));
    };
    Ok(user.user_id.clone())
}
