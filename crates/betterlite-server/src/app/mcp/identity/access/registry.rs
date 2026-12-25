mod tests;

use betterlite_mcp::ceilings::live::ExpansionReads;
use betterlite_mcp::registry::permissions::PermissionExpansion as _;
use betterlite_mcp::registry::servers::{ServerRegistry, SharedRegistry};
use betterlite_mcp::server_grants::{RegistryGrantReads, ToolGrants};

// global_mcp_server_manager's expansion for B4669's grants, over the live registry under its lock for each read
#[derive(Clone)]
pub struct LiveRegistry {
    pub servers: SharedRegistry,
}

impl RegistryGrantReads for LiveRegistry {
    async fn expand_permission_list(&self, identifiers: &[String]) -> Vec<String> {
        self.servers
            .read()
            .await
            .expand_permission_list(identifiers)
    }

    async fn expand_tool_permissions(&self, tool_permissions: Option<&ToolGrants>) -> ToolGrants {
        self.servers
            .read()
            .await
            .expand_tool_permissions(tool_permissions)
    }

    // the all-proxy-mcpservers team grant: get_registry().keys(), config servers first
    async fn registry_server_ids(&self) -> Vec<String> {
        self.servers
            .read()
            .await
            .get_registry()
            .into_iter()
            .map(|server| server.fields.server_id.clone())
            .collect()
    }
}

// B4670's sync expansion, over the registry view the access check holds for its whole run
pub struct RegistryView<'registry> {
    pub servers: &'registry ServerRegistry,
}

impl ExpansionReads for RegistryView<'_> {
    fn expand_permission_list(&self, identifiers: &[String]) -> Vec<String> {
        self.servers.expand_permission_list(identifiers)
    }

    fn expand_tool_permissions(&self, tool_permissions: Option<&ToolGrants>) -> ToolGrants {
        self.servers.expand_tool_permissions(tool_permissions)
    }
}
