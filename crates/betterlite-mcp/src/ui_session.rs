use crate::access::{AccessError, AccessReads, McpAccess, RegistryReads};
use crate::auth::object_permission_hydration::reads::ObjectPermission;
use crate::ceilings::reads::CeilingReads;
use crate::server_grants::GrantReads;
use betterlite_auth::admitted_user::DelegatedHuman;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_auth::session_auth::{
    admitted_user_context, build_effective_auth_contexts, own_grant_view,
};
use betterlite_auth::source_auth::source_identity;
use betterlite_auth::ui_session_identity::{UiSessionTeams, is_ui_session_credential};
use contexts::is_keyless_mcp_subject;
use std::collections::BTreeSet;
use std::future::Future;
use toolsets::{GrantSource, load_permission, restricts_mcp};

pub mod contexts;
mod tests;
pub mod toolsets;

#[derive(Debug, thiserror::Error)]
pub enum SessionReadError {
    #[error("{0}")]
    Failed(String),
}
#[derive(Debug, thiserror::Error)]
pub enum UiSessionError {
    #[error(transparent)]
    Access(#[from] AccessError),
    #[error(transparent)]
    Read(#[from] SessionReadError),
}
pub trait SessionReads: Send + Sync {
    fn key_object_permission_hydrated(
        &self,
        auth: &UserAPIKeyAuth,
    ) -> impl Future<Output = Result<Option<ObjectPermission>, SessionReadError>> + Send;
    fn team_object_permission(
        &self,
        auth: &UserAPIKeyAuth,
    ) -> impl Future<Output = Result<Option<ObjectPermission>, SessionReadError>> + Send;
}
pub trait ContextServers: Send + Sync {
    fn allowed_servers(
        &self,
        auth: &UserAPIKeyAuth,
    ) -> impl Future<Output = Result<Vec<String>, UiSessionError>> + Send;
}
pub struct UiSession<
    R: AccessReads,
    V: RegistryReads,
    G: GrantReads,
    C: CeilingReads,
    H: DelegatedHuman,
    S: SessionReads,
    U: UiSessionTeams,
> {
    pub access: McpAccess<R, V, G, C, H>,
    pub reads: S,
    pub teams: U,
}
impl<
    R: AccessReads,
    V: RegistryReads,
    G: GrantReads,
    C: CeilingReads,
    H: DelegatedHuman,
    S: SessionReads,
    U: UiSessionTeams,
> UiSession<R, V, G, C, H, S, U>
{
    pub async fn acting_user_auth(&self, auth: &UserAPIKeyAuth) -> UserAPIKeyAuth {
        if !is_ui_session_credential(auth) || own_grant_view(auth).has_admin_view {
            return auth.clone();
        }
        admitted_user_context(auth, &self.access.human)
            .await
            .unwrap_or_else(|| auth.clone())
    }
    pub async fn can_access_mcp_server<L>(
        &self,
        auth: &UserAPIKeyAuth,
        server_id: &str,
        lister: &L,
    ) -> Result<bool, UiSessionError>
    where
        L: ContextServers,
    {
        for context in build_effective_auth_contexts(auth, &self.teams, &self.access.human).await {
            if lister
                .allowed_servers(&context)
                .await?
                .iter()
                .any(|id| id == server_id)
            {
                return Ok(true);
            }
        }
        Ok(false)
    }
    pub async fn toolset_grant_contexts(&self, auth: &UserAPIKeyAuth) -> Vec<UserAPIKeyAuth> {
        if !is_keyless_mcp_subject(auth) {
            return vec![auth.clone()];
        }
        let acting = admitted_user_context(auth, &self.access.human).await;
        self.access
            .admitted_subject_sources(acting.as_ref().unwrap_or(auth), None)
            .await
    }
    pub async fn own_toolset_ids(&self, context: &UserAPIKeyAuth) -> Option<Vec<String>> {
        let own = own_grant_view(context);
        if !own.has_object_permission && own.object_permission_id.is_none() {
            return None;
        }
        match load_permission(&self.reads, context, GrantSource::Own).await {
            Some(row) if !restricts_mcp(Some(&row)) => None,
            Some(row) => Some(row.mcp_toolsets.unwrap_or_default()),
            None => Some(Vec::new()),
        }
    }
    pub async fn inherited_toolset_ids(&self, context: &UserAPIKeyAuth) -> Vec<String> {
        load_permission(&self.reads, context, GrantSource::Team)
            .await
            .and_then(|row| row.mcp_toolsets)
            .unwrap_or_default()
    }
    pub async fn context_toolset_ids(
        &self,
        context: &UserAPIKeyAuth,
        inherits_team: bool,
    ) -> Vec<String> {
        if let Some(own) = self.own_toolset_ids(context).await {
            return own;
        }
        if !inherits_team || source_identity(context).team_id.is_none() {
            return Vec::new();
        }
        self.inherited_toolset_ids(context).await
    }
    pub async fn granted_toolset_ids(&self, auth: &UserAPIKeyAuth) -> BTreeSet<String> {
        let inherits =
            is_keyless_mcp_subject(auth) || !self.access.settings.require_key_mcp_access_defined;
        let mut granted = BTreeSet::new();
        for context in self.toolset_grant_contexts(auth).await {
            granted.extend(self.context_toolset_ids(&context, inherits).await);
        }
        granted
    }
}
