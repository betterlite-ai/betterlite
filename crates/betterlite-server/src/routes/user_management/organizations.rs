use super::Effects;
use crate::organization_create::access::{DatabaseUserLookup, OrgAccessError, verify_org_access};
use crate::organization_create::caller::OrgCaller;
use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::user_api_key_has_admin_view;
use betterlite_server_management::key_create_caller::CreateCaller;
use betterlite_server_management::organization_members::service::add::add_members;
use betterlite_server_management::organization_members::service::{
    AddContext, MemberAccess, MemberAccessError, MemberCaller, MemberDefaults,
};
use betterlite_server_management::organization_members::store::postgres::PostgresMemberStore;
use betterlite_server_management::user_fields::membership::{
    OrganizationAddCall, OrganizationAddError, OrganizationMemberAdder,
};

#[async_trait]
impl OrganizationMemberAdder for Effects<'_> {
    async fn add_member(&self, call: OrganizationAddCall<'_>) -> Result<(), OrganizationAddError> {
        let identity =
            CreateCaller::from_auth(call.caller).map_err(|error| OrganizationAddError {
                message: error.to_string(),
            })?;
        let caller = MemberCaller {
            user_id: identity.user_id,
            user_role: identity.user_role.map(|role| role.to_string()),
            admin_view: user_api_key_has_admin_view(call.caller),
        };
        let defaults = MemberDefaults {
            settings: self.engine.server.config.sections.member_row_write.clone(),
            params: self
                .engine
                .server
                .config
                .sections
                .auth_user_lookup
                .default_internal_user_params
                .clone(),
        };
        let store = PostgresMemberStore::new(self.stores.writer.as_ref());
        let context = AddContext {
            store: Some(&store),
            access: self,
            caller: &caller,
            defaults: &defaults,
        };
        add_members(&context, call.request)
            .await
            .map(|_added| ())
            .map_err(|error| OrganizationAddError {
                message: error.to_string(),
            })
    }
}

#[async_trait]
impl MemberAccess for Effects<'_> {
    async fn verify(
        &self,
        organization_id: &str,
        caller: &MemberCaller,
    ) -> Result<(), MemberAccessError> {
        let identity = OrgCaller {
            user_id: caller.user_id.clone(),
            user_role: None,
            models: Vec::new(),
            admin_view: caller.admin_view,
        };
        verify_org_access(
            organization_id,
            &identity,
            &DatabaseUserLookup {
                store: self.stores.writer.as_ref(),
            },
        )
        .await
        .map_err(|error| match error {
            OrgAccessError::Denied => MemberAccessError::Denied,
            OrgAccessError::DatabaseNotConnected => MemberAccessError::DatabaseNotConnected,
            OrgAccessError::Session(_)
            | OrgAccessError::MembershipRead(_)
            | OrgAccessError::Record(_) => MemberAccessError::Unavailable,
        })
    }
}
