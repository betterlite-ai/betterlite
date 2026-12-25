mod tests;

use std::collections::BTreeMap;
use std::sync::PoisonError;

use betterlite_config::sections::mcp_env_values::StdioPolicy;
use betterlite_mcp::access::{AccessReadError, RegistryReads};
use betterlite_mcp::auth::object_permission_hydration::reads::ObjectPermissionReads as _;
use betterlite_mcp::ceilings::live::ExpansionReads;
use betterlite_mcp::registry::permissions::PermissionExpansion as _;
use betterlite_mcp::registry::servers::{ServerRegistry, SharedRegistry};
use betterlite_mcp::registry::tool_owner::ToolOwnerLookups as _;
use betterlite_mcp::registry_reload::ports::SharedToolOwners;
use betterlite_mcp::server_grants::{RegistryGrantReads, ToolGrants};
use betterlite_mcp::server_utils::prefixes::PrefixPolicy;

use super::permissions::ServerObjectPermissions;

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

// B4671's registry port: the same view, the tool owners and the toolset resolution the object permission reads own
pub struct AccessRegistry<'registry> {
    pub servers: &'registry ServerRegistry,
    pub owners: &'registry SharedToolOwners,
    pub prefixes: &'registry PrefixPolicy,
    pub stdio: &'registry StdioPolicy,
    pub permissions: &'registry ServerObjectPermissions,
}

impl RegistryReads for AccessRegistry<'_> {
    fn expand_permission_list(&self, names: &[String]) -> Result<Vec<String>, AccessReadError> {
        Ok(self.servers.expand_permission_list(names))
    }

    // resolve_toolset_tool_permissions, the one B4668's toolset grants call
    async fn resolve_toolset_scope(
        &self,
        ids: &[String],
        fresh: bool,
    ) -> Result<BTreeMap<String, Vec<String>>, AccessReadError> {
        self.permissions
            .resolve_toolset_grants(ids, fresh)
            .await
            .map_err(|error| AccessReadError::Failed(error.to_string()))
    }

    // _get_mcp_server_from_tool_name over the owner map the catalog fills
    fn server_id_for_tool(&self, name: &str) -> Result<Option<String>, AccessReadError> {
        let owners = self.owners.read().unwrap_or_else(PoisonError::into_inner);
        Ok(self
            .servers
            .server_for_tool_name(name, &owners, self.prefixes, self.stdio)
            .map(|server| server.fields.server_id.clone()))
    }
}
