#![cfg(test)]
use crate::auth::object_permission_hydration::error::UnloadableEntitlementError;
use crate::auth::object_permission_hydration::reads::ObjectPermission;
use crate::auth::object_permission_hydration::record::McpAuth;
use crate::server_grants::ToolGrants;
use crate::tool_access::ToolAccess;
use crate::tool_access::ToolReadError;
use crate::tool_access::ToolReads;
use crate::tool_access::tests::support;
use betterlite_auth::admitted_key::key_identity;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_auth::source_auth::source_identity;
use std::convert::Infallible;
use std::future::ready;
use std::sync::Mutex;
use support::{Reads, auth};

#[derive(Default)]
pub(crate) struct Tools {
    pub team: Option<ObjectPermission>,
    pub sets: ToolGrants,
    pub open: Vec<String>,
    pub fault: Option<&'static str>,
    pub calls: Mutex<Vec<String>>,
}
impl ToolReads for Tools {
    type Error = Infallible;
    fn key_object_permission(&self, auth: &UserAPIKeyAuth) -> Option<ObjectPermission> {
        if self.fault == Some("admitted") {
            assert!(!key_identity(auth).mcp_admitted_user_subject);
        }
        self.calls
            .lock()
            .unwrap()
            .push(format!("key:{:?}", source_identity(auth).team_id));
        McpAuth::from_auth(auth).unwrap().object_permission
    }
    fn team_object_permission(
        &self,
        auth: &UserAPIKeyAuth,
    ) -> impl Future<Output = Result<Option<ObjectPermission>, ToolReadError<Infallible>>> + Send
    {
        self.calls
            .lock()
            .unwrap()
            .push(format!("team:{:?}", source_identity(auth).team_id));
        if self.fault == Some("team") {
            return ready(Err(ToolReadError::Failed("team".to_owned())));
        }
        ready(Ok(source_identity(auth)
            .team_id
            .and_then(|_| self.team.clone())))
    }
    fn toolset_tools_for_server(
        &self,
        permission: Option<&ObjectPermission>,
        server_id: &str,
        fresh: bool,
    ) -> impl Future<Output = Result<Option<Vec<String>>, ToolReadError<Infallible>>> + Send {
        self.calls.lock().unwrap().push(format!("sets:{fresh}"));
        if self.fault == Some("unloadable") {
            return ready(Err(ToolReadError::Unloadable(
                UnloadableEntitlementError::toolsets(&["lost".to_owned()]),
            )));
        }
        ready(Ok(permission
            .and_then(|row| row.mcp_toolsets.as_ref())
            .and_then(|_| self.sets.get(server_id))
            .cloned()))
    }
    fn operator_open_server_ids(
        &self,
        _auth: &UserAPIKeyAuth,
    ) -> impl Future<Output = Result<Vec<String>, ToolReadError<Infallible>>> + Send {
        ready(if self.fault == Some("open") {
            Err(ToolReadError::Failed("open".to_owned()))
        } else {
            Ok(self.open.clone())
        })
    }
    fn expand_tool_permissions(&self, map: Option<&ToolGrants>) -> ToolGrants {
        map.cloned().unwrap_or_default()
    }
}
pub(crate) type Resolver = ToolAccess<Reads, Reads, Reads, Reads, Reads, Tools>;
pub(crate) fn resolver() -> Resolver {
    ToolAccess {
        access: support::access(),
        tools: Tools::default(),
    }
}
pub(crate) fn key(tools: &str) -> UserAPIKeyAuth {
    auth(&format!(
        r#"{{"team_id":"team","object_permission":{{"object_permission_id":"own","mcp_tool_permissions":{{"server":{tools}}}}}}}"#
    ))
}
pub(crate) fn managed(context: &str) -> UserAPIKeyAuth {
    use betterlite_auth::managed_admission::managed_token;
    use betterlite_auth::request_quota_view::{RequestQuotaViewExt as _, ServerOnlyFields};
    let mut caller = managed_token(
        serde_json::from_str(r#"{"agent_id":"agent"}"#).unwrap(),
        serde_json::from_str(context).unwrap(),
    )
    .unwrap();
    caller.attach_server_only_fields(ServerOnlyFields {
        managed_agent_policy: Some(
            serde_json::from_str(
                r#"{"agent_id":"agent","agent_name":"Agent","agent_card_params":{}}"#,
            )
            .unwrap(),
        ),
        invoked_agent_id: None,
        invoked_agent_policy: None,
        source_team_rpm_limits: None,
    });
    caller
}
