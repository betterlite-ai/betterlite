#![cfg(test)]
use super::support::{Reads, permission};
use crate::auth::object_permission_hydration::reads::{
    CachedLink, EndUserEntitlement, ObjectPermission, ObjectPermissionReads, OrgPermissionLink,
};
use crate::server_grants::error::GrantReadError;
use crate::server_grants::{GrantReads, RegistryGrantReads, TeamRecord, ToolGrants};
use std::convert::Infallible;
use std::future::ready;

type Answer<T> = Result<T, Infallible>;
impl ObjectPermissionReads for Reads {
    type Error = Infallible;
    fn has_database(&self) -> bool {
        self.0.lock().unwrap().database
    }
    fn management_ttl(&self) -> f64 {
        60.0_f64
    }
    fn cached_link(&self, _key: &str) -> impl Future<Output = Answer<CachedLink>> + Send {
        ready(Ok(CachedLink::NoUsableLink))
    }
    fn store_link(
        &self,
        _key: &str,
        _value: &str,
        _ttl: f64,
    ) -> impl Future<Output = Answer<()>> + Send {
        ready(Ok(()))
    }
    fn permission(
        &self,
        _id: &str,
        _fresh: bool,
    ) -> impl Future<Output = Answer<Option<ObjectPermission>>> + Send {
        ready(Ok(None))
    }
    fn team_permission(
        &self,
        team_id: &str,
        _fresh: bool,
    ) -> impl Future<Output = Answer<Option<ObjectPermission>>> + Send {
        ready(Ok(self
            .0
            .lock()
            .unwrap()
            .grants
            .get(team_id)
            .map(|servers| permission(servers))))
    }
    fn org_object_permission_link(
        &self,
        _id: &str,
    ) -> impl Future<Output = Answer<OrgPermissionLink>> + Send {
        ready(Ok(OrgPermissionLink::NoPermission))
    }
    fn end_user_entitlement(
        &self,
        _id: &str,
    ) -> impl Future<Output = Answer<Option<EndUserEntitlement>>> + Send {
        ready(Ok(None))
    }
    fn user_object_permission_link(
        &self,
        _id: &str,
        _fresh: bool,
    ) -> impl Future<Output = Answer<Option<String>>> + Send {
        ready(Ok(None))
    }
    fn agent_object_permission_link(
        &self,
        _id: &str,
    ) -> impl Future<Output = Answer<Option<String>>> + Send {
        ready(Ok(None))
    }
    fn resolve_toolset_grants(
        &self,
        _ids: &[String],
        _fresh: bool,
    ) -> impl Future<Output = Answer<ToolGrants>> + Send {
        ready(Ok(ToolGrants::new()))
    }
}
impl RegistryGrantReads for Reads {
    fn expand_permission_list(
        &self,
        identifiers: &[String],
    ) -> impl Future<Output = Vec<String>> + Send {
        ready(identifiers.to_vec())
    }
    fn expand_tool_permissions(
        &self,
        tool_permissions: Option<&ToolGrants>,
    ) -> impl Future<Output = ToolGrants> + Send {
        ready(tool_permissions.cloned().unwrap_or_default())
    }
    fn registry_server_ids(&self) -> impl Future<Output = Vec<String>> + Send {
        ready(Vec::new())
    }
}
impl GrantReads for Reads {
    type Permissions = Self;
    type Registry = Self;
    fn permissions(&self) -> &Self {
        self
    }
    fn registry(&self) -> &Self {
        self
    }
    async fn team(
        &self,
        team_id: &str,
        requires_fresh_policy: bool,
    ) -> Result<Option<TeamRecord>, GrantReadError> {
        let object_permission = self
            .team_permission(team_id, requires_fresh_policy)
            .await
            .unwrap();
        Ok(Some(TeamRecord {
            blocked: false,
            access_group_ids: Vec::new(),
            object_permission,
        }))
    }
    fn user_team_ids(
        &self,
        _user_id: &str,
        _requires_fresh_policy: bool,
    ) -> impl Future<Output = Result<Option<Vec<String>>, GrantReadError>> + Send {
        ready(Ok(Some(self.0.lock().unwrap().roster.clone())))
    }
    fn access_group_server_ids(
        &self,
        _access_group_ids: &[String],
        _fresh: bool,
    ) -> impl Future<Output = Result<Vec<String>, GrantReadError>> + Send {
        ready(Ok(Vec::new()))
    }
    fn servers_from_access_groups(
        &self,
        _access_group_ids: &[String],
        _fresh: bool,
    ) -> impl Future<Output = Result<Vec<String>, GrantReadError>> + Send {
        ready(Ok(Vec::new()))
    }
}
