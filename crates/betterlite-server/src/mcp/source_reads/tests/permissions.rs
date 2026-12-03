use betterlite_auth::agent_access_groups::reads::AccessGroupReads;
use betterlite_auth::auth_team_lookup::error::TeamLookupError;
use betterlite_db::resource_rows::access_group::AccessGroupTable;
use betterlite_mcp::auth::object_permission_hydration::reads::{
    CachedLink, EndUserEntitlement, ObjectPermission, ObjectPermissionReads, OrgPermissionLink,
};
use betterlite_mcp::server_grants::ToolGrants;
use std::collections::BTreeMap;
use std::convert::Infallible;
use std::future::ready;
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
    fn cached_link(
        &self,
        _key: &str,
    ) -> impl Future<Output = Result<CachedLink, Infallible>> + Send {
        ready(Ok(CachedLink::NoUsableLink))
    }
    fn store_link(
        &self,
        _key: &str,
        _value: &str,
        _ttl: f64,
    ) -> impl Future<Output = Result<(), Infallible>> + Send {
        ready(Ok(()))
    }
    fn permission(
        &self,
        _id: &str,
        _fresh: bool,
    ) -> impl Future<Output = Result<Option<ObjectPermission>, Infallible>> + Send {
        ready(Ok(None))
    }
    fn team_permission(
        &self,
        team_id: &str,
        _fresh: bool,
    ) -> impl Future<Output = Result<Option<ObjectPermission>, Infallible>> + Send {
        ready({
            self.calls
                .lock()
                .unwrap()
                .push(format!("permission:{team_id}"));
            Ok(None)
        })
    }

    fn org_object_permission_link(
        &self,
        _id: &str,
    ) -> impl Future<Output = Result<OrgPermissionLink, Infallible>> + Send {
        ready(Ok(OrgPermissionLink::NoPermission))
    }
    fn end_user_entitlement(
        &self,
        _id: &str,
    ) -> impl Future<Output = Result<Option<EndUserEntitlement>, Infallible>> + Send {
        ready(Ok(None))
    }
    fn user_object_permission_link(
        &self,
        _id: &str,
        _fresh: bool,
    ) -> impl Future<Output = Result<Option<String>, Infallible>> + Send {
        ready(Ok(None))
    }
    fn agent_object_permission_link(
        &self,
        _id: &str,
    ) -> impl Future<Output = Result<Option<String>, Infallible>> + Send {
        ready(Ok(None))
    }
    fn resolve_toolset_grants(
        &self,
        _ids: &[String],
        _fresh: bool,
    ) -> impl Future<Output = Result<ToolGrants, Infallible>> + Send {
        ready(Ok(BTreeMap::new()))
    }
}

impl AccessGroupReads for Reads {
    fn has_database(&self) -> bool {
        true
    }
    fn agent_access_group_ids(&self, _id: &str) -> impl Future<Output = Vec<String>> + Send {
        ready(Vec::new())
    }
    fn access_group(
        &self,
        access_group_id: &str,
        check_db_only: bool,
    ) -> impl Future<Output = Result<AccessGroupTable, TeamLookupError>> + Send {
        ready({
            self.calls
                .lock()
                .unwrap()
                .push(format!("group:{access_group_id}:{check_db_only}"));
            if access_group_id == "missing" {
                return ready(Err(TeamLookupError::NoDatabase));
            }
            Ok(serde_json::from_str(
                r#"{"access_group_id":"group","access_group_name":"Group","access_mcp_server_ids":["b","a"]}"#,
            )
            .unwrap())
        })
    }
}
