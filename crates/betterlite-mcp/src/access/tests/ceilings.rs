#![cfg(test)]
use super::support::{Reads, permission};
use crate::auth::object_permission_hydration::reads::ObjectPermission;
use crate::ceilings::error::CeilingReadError;
use crate::ceilings::reads::{AdmissionMarks, CeilingReads};
use crate::server_grants::ToolGrants;
use betterlite_auth::admitted_key::key_identity;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_auth::source_auth::source_identity;
use std::convert::Infallible;

type Answer = Result<Option<ObjectPermission>, CeilingReadError<Infallible>>;
fn loaded(reads: &Reads, level: &str) -> Answer {
    let mut state = reads.0.lock().unwrap();
    state.calls.push(level.to_owned());
    if state.fault.as_deref() == Some(level) {
        return Err(CeilingReadError::Failed(level.to_owned()));
    }
    Ok(state.ceilings.get(level).map(|ids| permission(ids)))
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
    async fn org_object_permission(&self, _auth: Option<&UserAPIKeyAuth>) -> Answer {
        loaded(self, "org")
    }
    async fn end_user_object_permission(&self, _auth: Option<&UserAPIKeyAuth>) -> Answer {
        loaded(self, "end")
    }
    async fn user_object_permission(&self, _auth: Option<&UserAPIKeyAuth>) -> Answer {
        loaded(self, "user")
    }
    async fn agent_object_permission(&self, _auth: Option<&UserAPIKeyAuth>) -> Answer {
        loaded(self, "agent")
    }
    async fn team_object_permission(&self, _auth: Option<&UserAPIKeyAuth>) -> Answer {
        loaded(self, "team")
    }
    async fn servers_from_access_groups(
        &self,
        _groups: &[String],
        _fresh: bool,
    ) -> Result<Vec<String>, CeilingReadError<Infallible>> {
        Ok(Vec::new())
    }
    async fn team_servers(
        &self,
        _auth: Option<&UserAPIKeyAuth>,
    ) -> Result<Vec<String>, CeilingReadError<Infallible>> {
        Ok(self
            .0
            .lock()
            .unwrap()
            .grants
            .get("caller")
            .cloned()
            .unwrap_or_default())
    }
    async fn toolset_tool_permissions(
        &self,
        _permission: Option<&ObjectPermission>,
        _fresh: bool,
    ) -> Result<ToolGrants, CeilingReadError<Infallible>> {
        Ok(ToolGrants::new())
    }
    async fn toolset_tools_for_server(
        &self,
        _permission: Option<&ObjectPermission>,
        _id: &str,
        _fresh: bool,
    ) -> Result<Option<Vec<String>>, CeilingReadError<Infallible>> {
        Ok(None)
    }
    fn expand_permission_list(&self, names: &[String]) -> Vec<String> {
        names.to_vec()
    }
    fn expand_tool_permissions(&self, tools: Option<&ToolGrants>) -> ToolGrants {
        tools.cloned().unwrap_or_default()
    }
    async fn agent_access_group_server_ids(
        &self,
        _id: &str,
    ) -> Result<Option<Vec<String>>, CeilingReadError<Infallible>> {
        Ok(self.0.lock().unwrap().agent_groups.clone())
    }
    async fn agent_caller_auth(
        &self,
        _auth: &UserAPIKeyAuth,
    ) -> Result<Option<UserAPIKeyAuth>, CeilingReadError<Infallible>> {
        let mut state = self.0.lock().unwrap();
        state.calls.push("caller".to_owned());
        if state.fault.as_deref() == Some("caller") {
            return Err(CeilingReadError::Failed("caller".to_owned()));
        }
        Ok(state.caller.clone())
    }
    fn is_managed_agent(&self, auth: Option<&UserAPIKeyAuth>) -> bool {
        auth.is_some_and(|key| source_identity(key).has_managed_agent_policy)
    }
}
