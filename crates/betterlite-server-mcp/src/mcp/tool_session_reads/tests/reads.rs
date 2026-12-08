#![cfg(test)]
use crate::mcp::tool_session_reads::RegistryTools;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_mcp::auth::object_permission_hydration::reads::{
    CachedLink, EndUserEntitlement, ObjectPermission, ObjectPermissionReads, OrgPermissionLink,
};
use betterlite_mcp::ceilings::live::ExpansionReads;
use betterlite_mcp::server_grants::ToolGrants;
use betterlite_mcp::tool_access::ToolReadError;
use std::future::ready;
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
    fn cached_link(&self, _key: &str) -> impl Future<Output = Result<CachedLink, Error>> + Send {
        ready(Ok(CachedLink::NoPermission))
    }
    fn store_link(
        &self,
        _key: &str,
        _value: &str,
        _ttl: f64,
    ) -> impl Future<Output = Result<(), Error>> + Send {
        ready(Ok(()))
    }
    fn permission(
        &self,
        _id: &str,
        _fresh: bool,
    ) -> impl Future<Output = Result<Option<ObjectPermission>, Error>> + Send {
        ready(Err(Error::other("permission")))
    }
    fn team_permission(
        &self,
        _id: &str,
        _fresh: bool,
    ) -> impl Future<Output = Result<Option<ObjectPermission>, Error>> + Send {
        ready(Err(Error::other("team")))
    }
    fn org_object_permission_link(
        &self,
        _id: &str,
    ) -> impl Future<Output = Result<OrgPermissionLink, Error>> + Send {
        ready(Ok(OrgPermissionLink::NoPermission))
    }
    fn end_user_entitlement(
        &self,
        _id: &str,
    ) -> impl Future<Output = Result<Option<EndUserEntitlement>, Error>> + Send {
        ready(Ok(None))
    }
    fn user_object_permission_link(
        &self,
        _id: &str,
        _fresh: bool,
    ) -> impl Future<Output = Result<Option<String>, Error>> + Send {
        ready(Ok(None))
    }
    fn agent_object_permission_link(
        &self,
        _id: &str,
    ) -> impl Future<Output = Result<Option<String>, Error>> + Send {
        ready(Ok(None))
    }
    fn resolve_toolset_grants(
        &self,
        _ids: &[String],
        _fresh: bool,
    ) -> impl Future<Output = Result<ToolGrants, Error>> + Send {
        ready(Ok(ToolGrants::new()))
    }
}
impl ExpansionReads for Reads {
    fn expand_permission_list(&self, identifiers: &[String]) -> Vec<String> {
        identifiers.to_vec()
    }
    fn expand_tool_permissions(&self, tool_permissions: Option<&ToolGrants>) -> ToolGrants {
        tool_permissions.cloned().unwrap_or_default()
    }
}
impl RegistryTools for Reads {
    type Error = Error;
    fn operator_open_server_ids(
        &self,
        _auth: &UserAPIKeyAuth,
    ) -> impl Future<Output = Result<Vec<String>, ToolReadError<Error>>> + Send {
        ready(Ok(vec!["open".to_owned()]))
    }
}
