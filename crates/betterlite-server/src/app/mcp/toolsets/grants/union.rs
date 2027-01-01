mod tests;

use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_mcp::access::ServerAccess;
use betterlite_mcp::allowed_union::toolsets::ToolsetPermissions as _;
use betterlite_mcp::allowed_union::{GrantSource, ServerUnion, UnionError, UnionSettings};
use betterlite_mcp::ceilings::user::UserCeilings as _;
use betterlite_mcp::server_grants::ToolGrants;
use betterlite_server_mcp::mcp::union_reads::LiveUnionReads;

use super::Policy;
use crate::app::mcp::state::McpState;

pub(super) async fn resolve(
    policy: &Policy<'_>,
    ids: &[String],
    fresh: bool,
) -> Result<ToolGrants, UnionError> {
    let grants = policy.input.grants;
    let state = &grants.state;
    let mcp = McpState::shared(state);
    let tools = grants.store.repository();
    let servers = policy.server_rows();
    let union = ServerUnion {
        settings: UnionSettings {
            respects_scope: state.config.sections.mcp_allow_all_scope.respects_scope,
            toolset_ttl_secs: mcp.core.settings.toolset_ttl_secs,
        },
        registry: &policy.input.registry,
        reads: LiveUnionReads {
            submitted: servers.as_ref(),
            toolsets: tools.client.as_ref().map(|_| &tools),
        },
        grants: policy,
        cache: grants.cache.clone(),
    };
    union.resolve_toolset_permissions(ids, fresh).await
}

impl GrantSource for &Policy<'_> {
    async fn managed_servers(
        &self,
        auth: Option<&UserAPIKeyAuth>,
    ) -> Result<Vec<String>, UnionError> {
        let Some(caller) = auth else {
            return Ok(Vec::new());
        };
        Box::pin(self.access_checks().managed_agent_servers(caller))
            .await
            .map_err(|error| UnionError::Failed(error.to_string()))
    }

    async fn access(&self, auth: Option<&UserAPIKeyAuth>) -> Result<ServerAccess, UnionError> {
        Box::pin(self.access_checks().server_access(auth, false))
            .await
            .map_err(|error| UnionError::Failed(error.to_string()))
    }

    async fn admin_unscoped(&self, auth: Option<&UserAPIKeyAuth>) -> Result<bool, UnionError> {
        Ok(self
            .access_checks()
            .ceilings
            .admin_view_unscoped(auth)
            .await)
    }
}
