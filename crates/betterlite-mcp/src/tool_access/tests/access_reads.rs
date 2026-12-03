#![cfg(test)]
use super::support::Reads;
use crate::access::{
    AccessReadError, AccessReads, BudgetState, RegistryReads, SourceTeam, ToolsetScope,
};
use crate::auth::object_permission_hydration::record::McpAuth;
use betterlite_auth::admitted_user::{AdmittedUserError, DelegatedHuman};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use std::future::ready;

type Answer<T> = Result<T, AccessReadError>;
impl AccessReads for Reads {
    fn has_database(&self) -> bool {
        self.0.lock().unwrap().database
    }
    fn team(
        &self,
        team_id: &str,
        _fresh: bool,
    ) -> impl Future<Output = Answer<Option<SourceTeam>>> + Send {
        let state = self.0.lock().unwrap();
        ready(Ok(state.roster.iter().find(|id| *id == team_id).map(
            |id| SourceTeam {
                team_id: id.clone(),
                organization_id: Some(format!("org-{id}")),
                member_user_ids: vec!["human".to_owned()],
                metadata_mcp_rpm_limit: None,
            },
        )))
    }
    fn team_budget_state(
        &self,
        _team_id: &str,
        _org_id: Option<&str>,
        _auth: &UserAPIKeyAuth,
    ) -> impl Future<Output = Answer<BudgetState>> + Send {
        ready(Ok(BudgetState::Ok))
    }
    fn key_declares_mcp_scope(
        &self,
        auth: Option<&UserAPIKeyAuth>,
    ) -> impl Future<Output = Answer<bool>> + Send {
        let permission = auth.and_then(|key| McpAuth::from_auth(key).unwrap().object_permission);
        ready(Ok(permission.is_some_and(|row| row.mcp_servers.0.is_some())))
    }
    fn key_or_team_declares_toolsets(
        &self,
        _auth: Option<&UserAPIKeyAuth>,
    ) -> impl Future<Output = Answer<bool>> + Send {
        ready(Ok(false))
    }
    fn managed_agent_ceilings(
        &self,
        _auth: &UserAPIKeyAuth,
    ) -> impl Future<Output = Answer<Vec<Vec<String>>>> + Send {
        ready(
            if self.0.lock().unwrap().fault.as_deref() == Some("managed") {
                Err(AccessReadError::Failed("managed".to_owned()))
            } else {
                Ok(Vec::new())
            },
        )
    }
}
impl RegistryReads for Reads {
    fn expand_permission_list(&self, names: &[String]) -> Answer<Vec<String>> {
        Ok(names.to_vec())
    }
    fn resolve_toolset_scope(
        &self,
        ids: &[String],
        fresh: bool,
    ) -> impl Future<Output = Answer<ToolsetScope>> + Send {
        ready(Ok(self
            .record(format!("scope:{ids:?}:{fresh}"))
            .scope
            .clone()))
    }
    fn server_id_for_tool(&self, _name: &str) -> Answer<Option<String>> {
        Ok(None)
    }
}
impl DelegatedHuman for Reads {
    fn reload_admitted_user(
        &self,
        _user_id: &str,
        _requires_fresh_policy: bool,
    ) -> impl Future<Output = Result<UserAPIKeyAuth, AdmittedUserError>> + Send {
        ready(
            self.0
                .lock()
                .unwrap()
                .human
                .clone()
                .ok_or(AdmittedUserError::InvalidCredential),
        )
    }
}
