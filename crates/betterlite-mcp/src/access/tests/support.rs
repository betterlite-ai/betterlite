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
use std::future::ready;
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
pub(crate) fn team_access(servers: &[&str]) -> Access {
    let resolver = access();
    {
        let mut state = resolver.reads.0.lock().unwrap();
        state.roster = strings(&["team"]);
        state.teams.insert("team".to_owned(), team("team"));
        state.grants.insert("team".to_owned(), strings(servers))
    };
    resolver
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
pub(crate) fn team(team_id: &str) -> SourceTeam {
    SourceTeam {
        team_id: team_id.to_owned(),
        organization_id: Some(format!("org-{team_id}")),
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
    fn team(
        &self,
        team_id: &str,
        fresh: bool,
    ) -> impl Future<Output = Result<Option<SourceTeam>, AccessReadError>> + Send {
        ready({
            let state = self.record(format!("team:{team_id}:{fresh}"));
            if state.fault.as_deref() == Some(team_id) {
                return ready(Err(AccessReadError::Failed(team_id.to_owned())));
            }
            Ok(state.teams.get(team_id).cloned())
        })
    }
    fn team_budget_state(
        &self,
        team_id: &str,
        org_id: Option<&str>,
        _auth: &UserAPIKeyAuth,
    ) -> impl Future<Output = Result<BudgetState, AccessReadError>> + Send {
        ready({
            let state = self.record(format!("budget:{team_id}:{org_id:?}"));
            if state.fault.as_deref() == Some("budget") {
                return ready(Err(AccessReadError::Failed("budget".to_owned())));
            }
            Ok(state
                .budget
                .get(team_id)
                .cloned()
                .unwrap_or(BudgetState::Ok))
        })
    }
    fn key_declares_mcp_scope(
        &self,
        auth: Option<&UserAPIKeyAuth>,
    ) -> impl Future<Output = Result<bool, AccessReadError>> + Send {
        ready({
            let record = auth.map(McpAuth::from_auth).transpose().unwrap();
            Ok(record
                .and_then(|key| key.object_permission)
                .is_some_and(|row| row.mcp_servers.0.is_some()))
        })
    }
    fn key_or_team_declares_toolsets(
        &self,
        _given: Option<&UserAPIKeyAuth>,
    ) -> impl Future<Output = Result<bool, AccessReadError>> + Send {
        ready(Ok(self.0.lock().unwrap().declared_toolsets))
    }
    fn managed_agent_ceilings(
        &self,
        _given: &UserAPIKeyAuth,
    ) -> impl Future<Output = Result<Vec<Vec<String>>, AccessReadError>> + Send {
        ready({
            let state = self.0.lock().unwrap();
            if state.fault.as_deref() == Some("managed") {
                return ready(Err(AccessReadError::Failed("managed".to_owned())));
            }
            Ok(state.managed_ceilings.clone())
        })
    }
}
impl RegistryReads for Reads {
    fn expand_permission_list(&self, names: &[String]) -> Result<Vec<String>, AccessReadError> {
        if self
            .0
            .lock()
            .map_err(|error| AccessReadError::Failed(error.to_string()))?
            .fault
            .as_deref()
            == Some("expand")
        {
            return Err(AccessReadError::Failed("expand".to_owned()));
        }
        Ok(names
            .iter()
            .map(|name| name.strip_prefix("alias:").unwrap_or(name).to_owned())
            .collect())
    }
    fn resolve_toolset_scope(
        &self,
        ids: &[String],
        fresh: bool,
    ) -> impl Future<Output = Result<ToolsetScope, AccessReadError>> + Send {
        ready({
            let state = self.record(format!("scope:{ids:?}:{fresh}"));
            if state.fault.as_deref() == Some("scope") {
                return ready(Err(AccessReadError::Failed("scope".to_owned())));
            }
            Ok(state.scope.clone())
        })
    }
    fn server_id_for_tool(&self, name: &str) -> Result<Option<String>, AccessReadError> {
        if self
            .0
            .lock()
            .map_err(|error| AccessReadError::Failed(error.to_string()))?
            .fault
            .as_deref()
            == Some("tool")
        {
            return Err(AccessReadError::Failed("tool".to_owned()));
        }
        Ok(name.strip_prefix("tool:").map(str::to_owned))
    }
}
impl DelegatedHuman for Reads {
    fn reload_admitted_user(
        &self,
        user_id: &str,
        requires_fresh_policy: bool,
    ) -> impl Future<Output = Result<UserAPIKeyAuth, AdmittedUserError>> + Send {
        ready({
            let state = self.record(format!("human:{user_id}:{requires_fresh_policy}"));
            state
                .human
                .clone()
                .ok_or(AdmittedUserError::InvalidCredential)
        })
    }
}
impl UserReads for Reads {
    fn has_database(&self) -> bool {
        true
    }
    fn user_by_id(
        &self,
        user_id: &str,
        _fresh: bool,
    ) -> impl Future<Output = Result<Option<LiteLLMUserTable>, ReadFault>> + Send {
        ready(Ok(Some(
            serde_json::from_str(&format!(
                r#"{{"user_id":"{user_id}","organization_id":"home"}}"#
            ))
            .unwrap(),
        )))
    }
    fn object_permission(
        &self,
        _id: &str,
        _fresh: bool,
    ) -> impl Future<Output = Result<Option<LiteLLMObjectPermissionTable>, ReadFault>> + Send {
        ready(Ok(None))
    }
}
impl TeamLimits for Reads {
    fn team_rpm_limits(
        &self,
        _auth: &UserAPIKeyAuth,
    ) -> impl Future<Output = Option<TeamRpmLimits>> + Send {
        ready(None)
    }
}

#[test]
fn admitted_fixture_is_marked_and_fresh_policy_is_internal() {
    let key = auth(r#"{"mcp_admitted_user_subject":true,"requires_fresh_policy":true}"#);
    assert!(!key_identity(&key).mcp_admitted_user_subject);
    assert!(!source_identity(&key).requires_fresh_policy);
}
