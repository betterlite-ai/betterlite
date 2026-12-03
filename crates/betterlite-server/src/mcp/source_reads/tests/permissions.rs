use betterlite_auth::agent_access_groups::reads::AccessGroupReads;
use betterlite_auth::auth_team_lookup::error::TeamLookupError;
use betterlite_db::resource_rows::access_group::AccessGroupTable;
use betterlite_mcp::auth::object_permission_hydration::reads::{
    CachedLink, EndUserEntitlement, ObjectPermission, ObjectPermissionReads, OrgPermissionLink,
};
use betterlite_mcp::server_grants::ToolGrants;
use std::collections::BTreeMap;
use std::convert::Infallible;
use std::sync::Mutex;

#[derive(Default)]
pub(super) struct Reads {
    pub calls: Mutex<Vec<String>>,
}
impl ObjectPermissionReads for Reads {
    type Error = Infallible;
    fn has_database(&self) -> bool {
        true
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
        self.calls.lock().unwrap().push(format!("permission:{id}"));
        Ok(None)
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

impl AccessGroupReads for Reads {
    fn has_database(&self) -> bool {
        true
    }
    async fn agent_access_group_ids(&self, _id: &str) -> Vec<String> {
        Vec::new()
    }
    async fn access_group(
        &self,
        id: &str,
        fresh: bool,
    ) -> Result<AccessGroupTable, TeamLookupError> {
        self.calls
            .lock()
            .unwrap()
            .push(format!("group:{id}:{fresh}"));
        if id == "missing" {
            return Err(TeamLookupError::NoDatabase);
        }
        Ok(
            serde_json::from_str(
                r#"{"access_group_id":"group","access_mcp_server_ids":["b","a"]}"#,
            )
            .unwrap(),
        )
    }
}
