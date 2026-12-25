use std::sync::Arc;

use async_trait::async_trait;
use betterlite_auth::admitted_user::AdmittedUserReload;
use betterlite_auth::auth_user_lookup::error::UserLookupError;
use betterlite_auth::auth_user_lookup::lookup::UserLookup;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_auth::session_auth::build_effective_auth_contexts;
use betterlite_auth::ui_session_identity::UiSessionTeams;
use betterlite_db::managed_resource_rows::mcp::McpServerTable;
use betterlite_mcp::allowed_union::UnionError;
use betterlite_mcp::registry::resolution::ServerAccessCheck;
use betterlite_mcp::ui_session::{SessionReadError, UiSession, UiSessionError};
use betterlite_server_mcp::mcp::management_server_access::AccessibleServerSources;
use betterlite_server_mcp::mcp::tool_session_reads::LiveSessionReads;

use super::grants::UnionServers;
use super::human::ServerTeamLimits;
use super::live::LiveAccess;
use super::permissions::PermissionReadError;

// B10070's UserLookup as UiSession's teams port, which UiSession holds by value
pub struct SessionTeams<'lookup> {
    pub users: &'lookup UserLookup,
}

#[async_trait]
impl UiSessionTeams for SessionTeams<'_> {
    fn has_database(&self) -> bool {
        UiSessionTeams::has_database(self.users)
    }

    async fn user_teams(
        &self,
        user_id: &str,
        fresh: bool,
    ) -> Result<Option<Vec<String>>, UserLookupError> {
        UiSessionTeams::user_teams(self.users, user_id, fresh).await
    }
}

// B4731's ServerAccessCheck: can_access_mcp_server over the dashboard contexts with the server manager as the lister
pub struct LiveServerAccess {
    pub access: Arc<LiveAccess>,
}

impl ServerAccessCheck for LiveServerAccess {
    type Error = UiSessionError;

    async fn can_access(
        &self,
        auth: &UserAPIKeyAuth,
        server_id: &str,
    ) -> Result<bool, UiSessionError> {
        let parts =
            self.access.parts().await.map_err(|error| {
                UiSessionError::Read(SessionReadError::Failed(error.to_string()))
            })?;
        let models = parts.models();
        let budgets = parts.budgets(&models);
        let session = UiSession {
            access: parts.access(&budgets),
            reads: LiveSessionReads {
                permissions: self.access.permissions.clone(),
            },
            teams: SessionTeams { users: parts.users },
        };
        let lister = UnionServers {
            union: parts.union(&session.access),
        };
        Box::pin(session.can_access_mcp_server(auth, server_id, &lister)).await
    }
}

// B10135's two reads beyond the registry: the dashboard contexts and the server manager's allowed tables
pub struct LiveAccessibleSources {
    pub access: Arc<LiveAccess>,
}

impl AccessibleServerSources for LiveAccessibleSources {
    type Error = UnionError;

    // the same teams port and delegated human LiveServerAccess builds its UiSession from
    async fn effective_auth_contexts(
        &self,
        auth: &UserAPIKeyAuth,
    ) -> Result<Vec<UserAPIKeyAuth>, UnionError> {
        let users = self
            .access
            .users
            .as_deref()
            .ok_or_else(|| UnionError::Failed(PermissionReadError::NotInstalled.to_string()))?;
        let human = AdmittedUserReload {
            users: self.access.reload.clone(),
            team_limits: ServerTeamLimits {
                access: Arc::clone(&self.access),
            },
        };
        Ok(Box::pin(build_effective_auth_contexts(auth, users, &human)).await)
    }

    async fn allowed_server_tables(
        &self,
        auth: &UserAPIKeyAuth,
    ) -> Result<Vec<McpServerTable>, UnionError> {
        let parts = self
            .access
            .parts()
            .await
            .map_err(|error| UnionError::Failed(error.to_string()))?;
        let models = parts.models();
        let budgets = parts.budgets(&models);
        let access = parts.access(&budgets);
        let union = parts.union(&access);
        Box::pin(union.allowed_tables(Some(auth))).await
    }
}
