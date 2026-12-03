#![cfg(test)]
use super::support::{Reads, permission};
use crate::auth::object_permission_hydration::reads::{
    CachedLink, EndUserEntitlement, ObjectPermission, ObjectPermissionReads, OrgPermissionLink,
};
use crate::server_grants::error::GrantReadError;
use crate::server_grants::{GrantReads, RegistryGrantReads, TeamRecord, ToolGrants};
use betterlite_auth::auth_user_lookup::error::UserLookupError;
use std::collections::BTreeMap;
use std::convert::Infallible;

impl ObjectPermissionReads for Reads {
    type Error = Infallible;
    fn has_database(&self) -> bool {
        self.0.lock().unwrap().database
    }
    fn management_ttl(&self) -> f64 {
        60.0_f64
    }
    async fn cached_link(&self, _key: &str) -> Result<CachedLink, Infallible> {
        Ok(CachedLink::NoUsableLink)
    }
    async fn store_link(&self, _key: &str, _value: &str, _ttl: f64) -> Result<(), Infallible> {
        Ok(())
    }
    async fn permission(
        &self,
        _id: &str,
        _fresh: bool,
    ) -> Result<Option<ObjectPermission>, Infallible> {
        Ok(None)
    }
    async fn team_permission(
        &self,
        id: &str,
        _fresh: bool,
    ) -> Result<Option<ObjectPermission>, Infallible> {
        Ok(self
            .0
            .lock()
            .unwrap()
            .grants
            .get(id)
            .map(|ids| permission(ids)))
    }
    async fn org_object_permission_link(&self, _id: &str) -> Result<OrgPermissionLink, Infallible> {
        Ok(OrgPermissionLink::NoPermission)
    }
    async fn end_user_entitlement(
        &self,
        _id: &str,
    ) -> Result<Option<EndUserEntitlement>, Infallible> {
        Ok(None)
    }
    async fn user_object_permission_link(
        &self,
        _id: &str,
        _fresh: bool,
    ) -> Result<Option<String>, Infallible> {
        Ok(None)
    }
    async fn agent_object_permission_link(&self, _id: &str) -> Result<Option<String>, Infallible> {
        Ok(None)
    }
    async fn resolve_toolset_grants(
        &self,
        _ids: &[String],
        _fresh: bool,
    ) -> Result<ToolGrants, Infallible> {
        Ok(BTreeMap::new())
    }
}
impl RegistryGrantReads for Reads {
    async fn expand_permission_list(&self, names: &[String]) -> Vec<String> {
        names.to_vec()
    }
    async fn expand_tool_permissions(&self, tools: Option<&ToolGrants>) -> ToolGrants {
        tools.cloned().unwrap_or_default()
    }
    async fn registry_server_ids(&self) -> Vec<String> {
        Vec::new()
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
    async fn team(&self, id: &str, fresh: bool) -> Result<Option<TeamRecord>, GrantReadError> {
        let mut state = self.0.lock().unwrap();
        state.calls.push(format!("grant:{id}:{fresh}"));
        let object_permission = if state.fault.as_deref() == Some("unloadable") {
            Some(
                serde_json::from_str(
                    r#"{"object_permission_id":"lost","mcp_toolsets":["missing"]}"#,
                )
                .unwrap(),
            )
        } else {
            state.grants.get(id).map(|ids| permission(ids))
        };
        Ok(Some(TeamRecord {
            blocked: false,
            access_group_ids: Vec::new(),
            object_permission,
        }))
    }
    async fn user_team_ids(
        &self,
        id: &str,
        fresh: bool,
    ) -> Result<Option<Vec<String>>, GrantReadError> {
        let mut state = self.0.lock().unwrap();
        state.calls.push(format!("roster:{id}:{fresh}"));
        if state.fault.as_deref() == Some("roster") {
            return Err(GrantReadError::User(UserLookupError::NoDatabase));
        }
        Ok(Some(state.roster.clone()))
    }
    async fn access_group_server_ids(
        &self,
        ids: &[String],
        _fresh: bool,
    ) -> Result<Vec<String>, GrantReadError> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        Ok(self.0.lock().unwrap().extras.clone())
    }
    async fn servers_from_access_groups(
        &self,
        _ids: &[String],
        _fresh: bool,
    ) -> Result<Vec<String>, GrantReadError> {
        Ok(Vec::new())
    }
}
