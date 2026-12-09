use std::collections::BTreeSet;

use async_trait::async_trait;
use betterlite_auth::user_roles::UserRole;
use betterlite_db::team_rows::member::MemberBase;
use betterlite_db::team_rows::team::LiteLLMTeamTable;
use betterlite_error::proxy_enums::special_proxy_strings::LITELLM_PROXY_ADMIN_NAME;

use crate::member_request_contracts::members::{
    OneOrMany, OrgMember, OrganizationMemberAddRequest,
};
use crate::member_request_contracts::organization::OrganizationTableWithMembers;
use crate::organization_members::error::MemberError;
use crate::organization_members::service::add::add_members;
use crate::organization_members::service::{
    AddContext, MemberAccess, MemberAccessError, MemberCaller, MemberDefaults,
};
use crate::organization_members::store::OrganizationMemberStore;

// add_member_to_organization behind a port, so the auto-add loop needs no database client of its own
#[async_trait]
pub trait OrganizationMemberAdd: Send + Sync {
    async fn add_member_to_organization(
        &self,
        organization_id: &str,
        user_id: &str,
    ) -> Result<(), MemberError>;
}

// add_member_to_organization does no organization access check of its own; its caller is an authenticated proxy admin
struct AllowAllAccess;

#[async_trait]
impl MemberAccess for AllowAllAccess {
    async fn verify(
        &self,
        _organization_id: &str,
        _caller: &MemberCaller,
    ) -> Result<(), MemberAccessError> {
        Ok(())
    }
}

// B828's add_member_to_organization: one internal_user membership, created on demand
pub struct B828MemberAdd<'context> {
    pub store: &'context dyn OrganizationMemberStore,
    pub caller: &'context MemberCaller,
    pub defaults: &'context MemberDefaults,
}

#[async_trait]
impl OrganizationMemberAdd for B828MemberAdd<'_> {
    async fn add_member_to_organization(
        &self,
        organization_id: &str,
        user_id: &str,
    ) -> Result<(), MemberError> {
        let request = OrganizationMemberAddRequest {
            member: OneOrMany::One(OrgMember {
                base: MemberBase {
                    user_id: Some(user_id.to_owned()),
                    user_email: None,
                },
                role: UserRole::InternalUser,
            }),
            organization_id: organization_id.to_owned(),
            max_budget_in_organization: None,
        };
        let context = AddContext {
            store: Some(self.store),
            access: &AllowAllAccess,
            caller: self.caller,
            defaults: self.defaults,
        };
        add_members(&context, &request).await?;
        Ok(())
    }
}

// ast-grep-ignore: no-long-names - LiteLLM's function name, so the move path reads the same as its Python
pub async fn auto_add_team_members_to_organization(
    team: &LiteLLMTeamTable,
    organization: &OrganizationTableWithMembers,
    members: &dyn OrganizationMemberAdd,
) {
    let existing: BTreeSet<&str> = organization
        .members
        .iter()
        .map(|membership| membership.user_id.as_str())
        .collect();
    let Some(organization_id) = organization.table.organization_id.as_deref() else {
        return;
    };
    for member in &team.fields.base.members_with_roles {
        let Some(user_id) = member.base.user_id.as_deref() else {
            continue;
        };
        if user_id == LITELLM_PROXY_ADMIN_NAME || existing.contains(user_id) {
            continue;
        }
        // the set is never updated, so a repeated roster id is added again, as LiteLLM does
        if let Err(error) = members
            .add_member_to_organization(organization_id, user_id)
            .await
        {
            tracing::debug!(
                user_id,
                error = %error,
                "_auto_add_team_members_to_organization: skipping user"
            );
        }
    }
}
