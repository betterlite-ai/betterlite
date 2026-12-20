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
use std::future::ready;

type PermissionAnswer = Result<Option<ObjectPermission>, Infallible>;
type GrantAnswer<T> = Result<T, GrantReadError>;

impl ObjectPermissionReads for Reads {
    type Error = Infallible;
    fn has_database(&self) -> bool {
        self.0.lock().unwrap().database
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
    fn permission(&self, _id: &str, _fresh: bool) -> impl Future<Output = PermissionAnswer> + Send {
        ready(Ok(None))
    }
    fn team_permission(
        &self,
        team_id: &str,
        _fresh: bool,
    ) -> impl Future<Output = PermissionAnswer> + Send {
        let state = self.0.lock().unwrap();
        ready(Ok(match state.fault.as_deref() {
            Some("unloadable") => Some(
                serde_json::from_str(
                    r#"{"object_permission_id":"lost","mcp_toolsets":["missing"]}"#,
                )
                .unwrap(),
            ),
            Some(_) | None => state.grants.get(team_id).map(|ids| permission(ids)),
        }))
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
    ) -> GrantAnswer<Option<TeamRecord>> {
        drop(self.record(format!("grant:{team_id}:{requires_fresh_policy}")));
        ObjectPermissionReads::team_permission(self, team_id, requires_fresh_policy)
            .await
            .map(|object_permission| {
                Some(TeamRecord {
                    blocked: false,
                    access_group_ids: Vec::new(),
                    object_permission,
                })
            })
            .map_err(|never| match never {})
    }
    fn user_team_ids(
        &self,
        user_id: &str,
        requires_fresh_policy: bool,
    ) -> impl Future<Output = GrantAnswer<Option<Vec<String>>>> + Send {
        self.query(
            format!("roster:{user_id}:{requires_fresh_policy}"),
            |state| {
                if state.fault.as_deref() == Some("roster") {
                    return Err(GrantReadError::User(UserLookupError::NoDatabase));
                }
                Ok(Some(state.roster.clone()))
            },
        )
    }
    fn access_group_server_ids(
        &self,
        access_group_ids: &[String],
        _fresh: bool,
    ) -> impl Future<Output = GrantAnswer<Vec<String>>> + Send {
        if access_group_ids.is_empty() {
            return ready(Ok(Vec::new()));
        }
        ready(Ok(self.0.lock().unwrap().extras.clone()))
    }
    fn servers_from_access_groups(
        &self,
        _ids: &[String],
        _fresh: bool,
    ) -> impl Future<Output = GrantAnswer<Vec<String>>> + Send {
        ready(Ok(Vec::new()))
    }
}
