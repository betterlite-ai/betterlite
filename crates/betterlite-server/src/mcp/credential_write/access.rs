use betterlite_auth::admitted_user::DelegatedHuman;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_auth::ui_session_identity::UiSessionTeams;
use betterlite_mcp::access::{AccessReads, RegistryReads};
use betterlite_mcp::ceilings::reads::CeilingReads;
use betterlite_mcp::server_grants::GrantReads;
use betterlite_mcp::ui_session::{ContextServers, SessionReads, UiSession, UiSessionError};
use std::future::Future;

// The manager and dashboard context resolver must travel together to preserve inherited grants.
pub trait ServerAccess: Sync {
    fn can_access(
        &self,
        auth: &UserAPIKeyAuth,
        server_id: &str,
    ) -> impl Future<Output = Result<bool, UiSessionError>> + Send;
}
impl<R, V, G, C, H, S, U, L> ServerAccess for (UiSession<R, V, G, C, H, S, U>, L)
where
    R: AccessReads,
    V: RegistryReads,
    G: GrantReads,
    C: CeilingReads,
    H: DelegatedHuman,
    S: SessionReads,
    U: UiSessionTeams,
    L: ContextServers,
{
    async fn can_access(
        &self,
        auth: &UserAPIKeyAuth,
        server_id: &str,
    ) -> Result<bool, UiSessionError> {
        self.0.can_access_mcp_server(auth, server_id, &self.1).await
    }
}
