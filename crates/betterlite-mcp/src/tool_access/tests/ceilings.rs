#![cfg(test)]
use super::support::{Reads, permission};
use crate::auth::object_permission_hydration::reads::ObjectPermission;
use crate::ceilings::error::CeilingReadError;
use crate::ceilings::reads::{AdmissionMarks, CeilingReads};
use crate::server_grants::ToolGrants;
use betterlite_auth::admitted_key::key_identity;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_auth::source_auth::{ManagedPolicy, source_identity};
use std::collections::BTreeMap;
use std::convert::Infallible;
use std::future::ready;

type CeilingAnswer<T> = Result<T, CeilingReadError<Infallible>>;
type Answer = CeilingAnswer<Option<ObjectPermission>>;
fn loaded(reads: &Reads, level: &str) -> Answer {
    let state = reads.record(level.to_owned());
    if state.fault.as_deref() == Some(level) {
        return Err(CeilingReadError::Failed(level.to_owned()));
    }
    Ok(state.ceilings.get(level).map(|ids| {
        let mut row = permission(ids);
        row.mcp_tool_permissions = Some(BTreeMap::from([("server".to_owned(), ids.clone())]));
        row
    }))
}
impl CeilingReads for Reads {
    type Error = Infallible;
    fn has_database(&self) -> bool {
        self.0.lock().unwrap().database
    }
    fn admission_marks(&self, auth: &UserAPIKeyAuth) -> AdmissionMarks {
        AdmissionMarks {
            admitted_user_subject: key_identity(auth).mcp_admitted_user_subject,
            explicit_grants_only: source_identity(auth).mcp_explicit_grants_only,
        }
    }
    fn requires_fresh_policy(&self, auth: Option<&UserAPIKeyAuth>) -> bool {
        auth.is_some_and(|key| source_identity(key).requires_fresh_policy)
    }
    fn org_object_permission(
        &self,
        _auth: Option<&UserAPIKeyAuth>,
    ) -> impl Future<Output = Answer> + Send {
        ready(loaded(self, "org"))
    }
    fn end_user_object_permission(
        &self,
        _auth: Option<&UserAPIKeyAuth>,
    ) -> impl Future<Output = Answer> + Send {
        ready(loaded(self, "end"))
    }
    fn user_object_permission(
        &self,
        _auth: Option<&UserAPIKeyAuth>,
    ) -> impl Future<Output = Answer> + Send {
        ready(loaded(self, "user"))
    }
    fn agent_object_permission(
        &self,
        _auth: Option<&UserAPIKeyAuth>,
    ) -> impl Future<Output = Answer> + Send {
        ready(loaded(self, "agent"))
    }
    fn team_object_permission(
        &self,
        _auth: Option<&UserAPIKeyAuth>,
    ) -> impl Future<Output = Answer> + Send {
        ready(loaded(self, "team"))
    }
    fn servers_from_access_groups(
        &self,
        _groups: &[String],
        _fresh: bool,
    ) -> impl Future<Output = CeilingAnswer<Vec<String>>> + Send {
        ready(Ok(Vec::new()))
    }
    fn team_servers(
        &self,
        _auth: Option<&UserAPIKeyAuth>,
    ) -> impl Future<Output = CeilingAnswer<Vec<String>>> + Send {
        ready(Ok(self
            .0
            .lock()
            .unwrap()
            .grants
            .get("caller")
            .cloned()
            .unwrap_or_default()))
    }
    fn toolset_tool_permissions(
        &self,
        _permission: Option<&ObjectPermission>,
        _fresh: bool,
    ) -> impl Future<Output = CeilingAnswer<ToolGrants>> + Send {
        ready(Ok(ToolGrants::new()))
    }
    fn toolset_tools_for_server(
        &self,
        _permission: Option<&ObjectPermission>,
        _id: &str,
        _fresh: bool,
    ) -> impl Future<Output = CeilingAnswer<Option<Vec<String>>>> + Send {
        ready(Ok(None))
    }
    fn expand_permission_list(&self, identifiers: &[String]) -> Vec<String> {
        identifiers.to_vec()
    }
    fn expand_tool_permissions(&self, tool_permissions: Option<&ToolGrants>) -> ToolGrants {
        tool_permissions.cloned().unwrap_or_default()
    }
    fn agent_access_group_server_ids(
        &self,
        _id: &str,
    ) -> impl Future<Output = CeilingAnswer<Option<Vec<String>>>> + Send {
        ready(Ok(self.0.lock().unwrap().agent_groups.clone()))
    }
    fn agent_caller_auth(
        &self,
        _auth: &UserAPIKeyAuth,
    ) -> impl Future<Output = CeilingAnswer<Option<UserAPIKeyAuth>>> + Send {
        let state = self.record("caller".to_owned());
        if state.fault.as_deref() == Some("caller") {
            return ready(Err(CeilingReadError::Failed("caller".to_owned())));
        }
        ready(Ok(state.caller.clone()))
    }
    fn is_managed_agent(&self, auth: Option<&UserAPIKeyAuth>) -> bool {
        auth.is_some_and(|key| {
            source_identity(key).has_managed_agent_policy == ManagedPolicy::Present
        })
    }
}
