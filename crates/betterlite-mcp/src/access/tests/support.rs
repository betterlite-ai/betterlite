#![cfg(test)]
use crate::access::{
    AccessReadError, AccessReads, AccessSettings, BudgetState, McpAccess, RegistryReads,
    SourceTeam, TeamRpmLimits, ToolsetScope,
};
use crate::auth::object_permission_hydration::record::McpAuth;
use crate::ceilings::Ceilings;
use crate::server_grants::ServerGrants;
use betterlite_auth::admitted_key::key_identity;
use betterlite_auth::admitted_user::{
    AdmittedUserError, AdmittedUserReload, DelegatedHuman, ReadFault, TeamLimits, UserReads,
};
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_auth::source_auth::source_identity;
use betterlite_db::budget_permission_rows::LiteLLMObjectPermissionTable;
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, MutexGuard};

#[derive(Default)]
pub(crate) struct State {
    pub database: bool,
    pub teams: BTreeMap<String, SourceTeam>,
    pub roster: Vec<String>,
    pub grants: BTreeMap<String, Vec<String>>,
    pub extras: Vec<String>,
    pub ceilings: BTreeMap<String, Vec<String>>,
    pub agent_groups: Option<Vec<String>>,
    pub managed_ceilings: Vec<Vec<String>>,
    pub scope: ToolsetScope,
    pub declared_toolsets: bool,
    pub fault: Option<String>,
    pub budget: BTreeMap<String, BudgetState>,
    pub calls: Vec<String>,
    pub human: Option<UserAPIKeyAuth>,
    pub caller: Option<UserAPIKeyAuth>,
}
#[derive(Clone, Default)]
pub(crate) struct Reads(pub Arc<Mutex<State>>);
impl Reads {
    pub(crate) fn record(&self, event: String) -> MutexGuard<'_, State> {
        let mut state = self.0.lock().unwrap();
        state.calls.push(event);
        state
    }
}
pub(crate) type Access = McpAccess<Reads, Reads, Reads, Reads, Reads>;

pub(crate) fn access() -> Access {
    let reads = Reads::default();
    reads.0.lock().unwrap().database = true;
    McpAccess {
        settings: AccessSettings::default(),
        reads: reads.clone(),
        registry: reads.clone(),
        grants: ServerGrants {
            reads: reads.clone(),
        },
        ceilings: Ceilings {
            reads: reads.clone(),
        },
        human: reads,
    }
}
pub(crate) fn auth(text: &str) -> UserAPIKeyAuth {
    UserAPIKeyAuth::construct(AuthInput::Dict(serde_json::from_str(text).unwrap())).unwrap()
}
pub(crate) fn permission(servers: &[String]) -> LiteLLMObjectPermissionTable {
    serde_json::from_str(&format!(
        r#"{{"object_permission_id":"permission","mcp_servers":{}}}"#,
        serde_json::to_string(servers).unwrap()
    ))
    .unwrap()
}
pub(crate) fn strings(values: &[&str]) -> Vec<String> {
    values.iter().map(|value| (*value).to_owned()).collect()
}
pub(crate) fn team(id: &str) -> SourceTeam {
    SourceTeam {
        team_id: id.to_owned(),
        organization_id: Some(format!("org-{id}")),
        member_user_ids: strings(&["human"]),
        metadata_mcp_rpm_limit: None,
    }
}
pub(crate) async fn admitted(fresh: bool) -> UserAPIKeyAuth {
    let reads = Reads::default();
    let reload = AdmittedUserReload {
        users: reads.clone(),
        team_limits: reads,
    };
    reload.reload("human", fresh).await.unwrap()
}
impl AccessReads for Reads {
    fn has_database(&self) -> bool {
        self.0.lock().unwrap().database
    }
    async fn team(&self, id: &str, fresh: bool) -> Result<Option<SourceTeam>, AccessReadError> {
        let state = self.record(format!("team:{id}:{fresh}"));
        if state.fault.as_deref() == Some(id) {
            return Err(AccessReadError::Failed(id.to_owned()));
        }
        Ok(state.teams.get(id).cloned())
    }
    async fn team_budget_state(
        &self,
        id: &str,
        org: Option<&str>,
        _auth: &UserAPIKeyAuth,
    ) -> Result<BudgetState, AccessReadError> {
        let state = self.record(format!("budget:{id}:{org:?}"));
        if state.fault.as_deref() == Some("budget") {
            return Err(AccessReadError::Failed("budget".to_owned()));
        }
        Ok(state.budget.get(id).cloned().unwrap_or(BudgetState::Ok))
    }
    async fn key_declares_mcp_scope(
        &self,
        given: Option<&UserAPIKeyAuth>,
    ) -> Result<bool, AccessReadError> {
        let record = given.map(McpAuth::from_auth).transpose().unwrap();
        Ok(record
            .and_then(|key| key.object_permission)
            .is_some_and(|row| row.mcp_servers.0.is_some()))
    }
    async fn key_or_team_declares_toolsets(
        &self,
        _given: Option<&UserAPIKeyAuth>,
    ) -> Result<bool, AccessReadError> {
        Ok(self.0.lock().unwrap().declared_toolsets)
    }
    async fn managed_agent_ceilings(
        &self,
        _given: &UserAPIKeyAuth,
    ) -> Result<Vec<Vec<String>>, AccessReadError> {
        let state = self.0.lock().unwrap();
        if state.fault.as_deref() == Some("managed") {
            return Err(AccessReadError::Failed("managed".to_owned()));
        }
        Ok(state.managed_ceilings.clone())
    }
}
impl RegistryReads for Reads {
    fn expand_permission_list(&self, names: &[String]) -> Result<Vec<String>, AccessReadError> {
        if self.0.lock().unwrap().fault.as_deref() == Some("expand") {
            return Err(AccessReadError::Failed("expand".to_owned()));
        }
        Ok(names
            .iter()
            .map(|name| name.strip_prefix("alias:").unwrap_or(name).to_owned())
            .collect())
    }
    async fn resolve_toolset_scope(
        &self,
        ids: &[String],
        fresh: bool,
    ) -> Result<ToolsetScope, AccessReadError> {
        let state = self.record(format!("scope:{ids:?}:{fresh}"));
        if state.fault.as_deref() == Some("scope") {
            return Err(AccessReadError::Failed("scope".to_owned()));
        }
        Ok(state.scope.clone())
    }
    fn server_id_for_tool(&self, name: &str) -> Result<Option<String>, AccessReadError> {
        if self.0.lock().unwrap().fault.as_deref() == Some("tool") {
            return Err(AccessReadError::Failed("tool".to_owned()));
        }
        Ok(name.strip_prefix("tool:").map(str::to_owned))
    }
}
impl DelegatedHuman for Reads {
    async fn reload_admitted_user(
        &self,
        id: &str,
        fresh: bool,
    ) -> Result<UserAPIKeyAuth, AdmittedUserError> {
        let state = self.record(format!("human:{id}:{fresh}"));
        state
            .human
            .clone()
            .ok_or(AdmittedUserError::InvalidCredential)
    }
}
impl UserReads for Reads {
    fn has_database(&self) -> bool {
        true
    }
    async fn user_by_id(
        &self,
        id: &str,
        _fresh: bool,
    ) -> Result<Option<LiteLLMUserTable>, ReadFault> {
        Ok(Some(
            serde_json::from_str(&format!(r#"{{"user_id":"{id}","organization_id":"home"}}"#))
                .unwrap(),
        ))
    }
    async fn object_permission(
        &self,
        _id: &str,
        _fresh: bool,
    ) -> Result<Option<LiteLLMObjectPermissionTable>, ReadFault> {
        Ok(None)
    }
}
impl TeamLimits for Reads {
    async fn team_rpm_limits(&self, _auth: &UserAPIKeyAuth) -> Option<TeamRpmLimits> {
        None
    }
}

#[test]
fn admitted_fixture_is_marked_and_fresh_policy_is_internal() {
    let key = auth(r#"{"mcp_admitted_user_subject":true,"requires_fresh_policy":true}"#);
    assert!(!key_identity(&key).mcp_admitted_user_subject);
    assert!(!source_identity(&key).requires_fresh_policy);
}
