use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_mcp::access::ServerAccess;
use betterlite_mcp::allowed_union::{GrantSource, UnionError};
use betterlite_mcp::ceilings::user::UserCeilings as _;
use betterlite_mcp::ui_session::{ContextServers, SessionReadError, UiSessionError};

use super::live::{AccessView, UnionView};

// MCPRequestHandler's three reads the server manager's union makes, over one access view and its ceilings
pub struct AccessGrants<'view> {
    pub access: &'view AccessView<'view>,
}

impl GrantSource for AccessGrants<'_> {
    // get_allowed_mcp_servers with its default keyless_source=False
    async fn managed_servers(
        &self,
        auth: Option<&UserAPIKeyAuth>,
    ) -> Result<Vec<String>, UnionError> {
        Box::pin(self.access.allowed_servers(auth, false))
            .await
            .map_err(|error| UnionError::Failed(error.to_string()))
    }

    async fn access(&self, auth: Option<&UserAPIKeyAuth>) -> Result<ServerAccess, UnionError> {
        Box::pin(self.access.server_access(auth, false))
            .await
            .map_err(|error| UnionError::Failed(error.to_string()))
    }

    async fn admin_unscoped(&self, auth: Option<&UserAPIKeyAuth>) -> Result<bool, UnionError> {
        Ok(Box::pin(self.access.ceilings.admin_view_unscoped(auth)).await)
    }
}

// global_mcp_server_manager.get_allowed_mcp_servers, the lister can_access_mcp_server walks each context with
pub struct UnionServers<'view> {
    pub union: UnionView<'view>,
}

impl ContextServers for UnionServers<'_> {
    async fn allowed_servers(&self, auth: &UserAPIKeyAuth) -> Result<Vec<String>, UiSessionError> {
        Box::pin(self.union.allowed_servers(Some(auth), None))
            .await
            .map_err(|error| UiSessionError::Read(SessionReadError::Failed(error.to_string())))
    }
}
