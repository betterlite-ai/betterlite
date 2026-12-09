use async_trait::async_trait;
use betterlite_auth::membership_load::error::MembershipLoadError;
use betterlite_db::resource_rows::organization::OrganizationTable;
use betterlite_db::resource_rows::project::ProjectTable;
use betterlite_db::team_rows::membership::LiteLLMTeamMembership;
use betterlite_server_management::member_router_writes::dependencies::{
    DependencyObjectRows, MemberCatalog, MemberRouterServices,
};
use betterlite_server_management::member_router_writes::error::ObjectReadError;

// the membership and object rows the dependency check judges, already loaded by the inference entry
pub(super) struct AutoRouterObjects {
    pub(super) membership: Option<LiteLLMTeamMembership>,
    pub(super) organization: Option<OrganizationTable>,
    pub(super) project: Option<ProjectTable>,
}

#[async_trait]
impl DependencyObjectRows for AutoRouterObjects {
    async fn team_membership(
        &self,
        _user_id: &str,
        _team_id: &str,
    ) -> Result<Option<LiteLLMTeamMembership>, MembershipLoadError> {
        Ok(self.membership.clone())
    }

    async fn organization(
        &self,
        _organization_id: &str,
    ) -> Result<Option<OrganizationTable>, ObjectReadError> {
        Ok(self.organization.clone())
    }

    async fn project(&self, _project_id: &str) -> Result<Option<ProjectTable>, ObjectReadError> {
        Ok(self.project.clone())
    }
}

// authorize_member_auto_router_dependencies receives its rows instead of reading them a second time
pub(super) fn with_loaded_objects<'service>(
    base: &MemberRouterServices<'service>,
    objects: &'service dyn DependencyObjectRows,
) -> MemberRouterServices<'service> {
    MemberRouterServices {
        objects: Some(objects),
        admission: base.admission,
        catalog: MemberCatalog {
            catalog: base.catalog.catalog,
            model_group_alias: base.catalog.model_group_alias,
            routing_groups: base.catalog.routing_groups,
            inferred_provider: base.catalog.inferred_provider,
        },
        lookup: base.lookup,
        cipher: base.cipher,
    }
}
