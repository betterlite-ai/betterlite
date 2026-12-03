#![cfg(test)]
use crate::access::{AccessSettings, McpAccess, ToolsetScope};
use crate::auth::object_permission_hydration::reads::ObjectPermission;
use crate::ceilings::Ceilings;
use crate::server_grants::ServerGrants;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_auth::source_auth::fixtures::admitted_subject;
use std::collections::BTreeMap;
use std::future::{Ready, ready};
use std::sync::{Arc, Mutex, MutexGuard};

#[derive(Default)]
pub(crate) struct State {
    pub database: bool,
    pub roster: Vec<String>,
    pub grants: BTreeMap<String, Vec<String>>,
    pub ceilings: BTreeMap<String, Vec<String>>,
    pub agent_groups: Option<Vec<String>>,
    pub scope: ToolsetScope,
    pub fault: Option<String>,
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
pub(crate) fn team_access(servers: &[&str]) -> Access {
    let access = access();
    {
        let mut state = access.reads.0.lock().unwrap();
        state.roster.push("team".to_owned());
        state.grants.insert("team".to_owned(), strings(servers))
    };
    access
}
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
pub(crate) fn permission(servers: &[String]) -> ObjectPermission {
    let mut row: ObjectPermission =
        serde_json::from_str(r#"{"object_permission_id":"permission"}"#).unwrap();
    row.mcp_servers.0 = Some(servers.to_vec());
    row
}
pub(crate) fn strings(values: &[&str]) -> Vec<String> {
    values.iter().map(|value| (*value).to_owned()).collect()
}
pub(crate) fn admitted(fresh: bool) -> Ready<UserAPIKeyAuth> {
    ready(
        admitted_subject(
            serde_json::from_str(r#"{"user_id":"human","org_id":"home"}"#).unwrap(),
            None,
            fresh,
        )
        .unwrap(),
    )
}
