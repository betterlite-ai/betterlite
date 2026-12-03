#![cfg(test)]
use crate::mcp::tool_session_reads::RegistryTools;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_mcp::auth::object_permission_hydration::reads::{
    CachedLink, EndUserEntitlement, ObjectPermission, ObjectPermissionReads, OrgPermissionLink,
};
use betterlite_mcp::ceilings::live::ExpansionReads;
use betterlite_mcp::server_grants::ToolGrants;
use betterlite_mcp::tool_access::ToolReadError;
use std::io::Error;

pub(super) struct Reads;
impl ObjectPermissionReads for Reads {
    type Error = Error;
    fn has_database(&self) -> bool {
        true
    }
    fn management_ttl(&self) -> f64 {
        60.0_f64
    }
    async fn cached_link(&self, _key: &str) -> Result<CachedLink, Error> {
        Ok(CachedLink::NoPermission)
    }
    async fn store_link(&self, _key: &str, _value: &str, _ttl: f64) -> Result<(), Error> {
        Ok(())
    }
    async fn permission(&self, _id: &str, _fresh: bool) -> Result<Option<ObjectPermission>, Error> {
        Err(Error::other("permission"))
    }
    async fn team_permission(
        &self,
        _id: &str,
        _fresh: bool,
    ) -> Result<Option<ObjectPermission>, Error> {
        Err(Error::other("team"))
    }
    async fn org_object_permission_link(&self, _id: &str) -> Result<OrgPermissionLink, Error> {
        Ok(OrgPermissionLink::NoPermission)
    }
    async fn end_user_entitlement(&self, _id: &str) -> Result<Option<EndUserEntitlement>, Error> {
        Ok(None)
    }
    async fn user_object_permission_link(
        &self,
        _id: &str,
        _fresh: bool,
    ) -> Result<Option<String>, Error> {
        Ok(None)
    }
    async fn agent_object_permission_link(&self, _id: &str) -> Result<Option<String>, Error> {
        Ok(None)
    }
    async fn resolve_toolset_grants(
        &self,
        _ids: &[String],
        _fresh: bool,
    ) -> Result<ToolGrants, Error> {
        Ok(ToolGrants::new())
    }
}
impl ExpansionReads for Reads {
    fn expand_permission_list(&self, identifiers: &[String]) -> Vec<String> {
        identifiers.to_vec()
    }
    fn expand_tool_permissions(&self, map: Option<&ToolGrants>) -> ToolGrants {
        map.cloned().unwrap_or_default()
    }
}
impl RegistryTools for Reads {
    type Error = Error;
    async fn operator_open_server_ids(
        &self,
        _auth: &UserAPIKeyAuth,
    ) -> Result<Vec<String>, ToolReadError<Error>> {
        Ok(vec!["open".to_owned()])
    }
}
