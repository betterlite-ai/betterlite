use std::collections::BTreeSet;

use betterlite_mcp::server_record::MCPServer;
use betterlite_mcp::server_utils::prefixes::{PrefixPolicy, iter_known_server_prefixes};

use crate::api::request_model_overrides::diagnostics::DiagnosticLevel;

use super::ports::{McpServerRegistry, ToolsetCatalog};
use super::records::SelectionDiagnostic;
use super::tools::{McpToolConfig, proxy_path_names};

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ServedNames {
    pub names: BTreeSet<String>,
    pub diagnostics: Vec<SelectionDiagnostic>,
}

pub async fn served_mcp_path_names<Registry, Catalog>(
    tools: &[McpToolConfig],
    registry: &Registry,
    catalog: &Catalog,
    policy: &PrefixPolicy,
) -> ServedNames
where
    Registry: McpServerRegistry,
    Catalog: ToolsetCatalog,
{
    let requested = proxy_path_names(tools);
    if requested.is_empty() {
        return ServedNames::default();
    }
    let servers = registry.registered_servers();
    let mut served = ServedNames::default();
    for name in requested {
        if registry_serves(&name, &servers, policy) {
            served.names.insert(name);
            continue;
        }
        if !catalog.has_database() {
            continue;
        }
        match catalog.toolset_by_name_cached(&name).await {
            Ok(Some(_toolset)) => {
                served.names.insert(name);
            }
            Ok(None) => {}
            Err(error) => served.diagnostics.push(SelectionDiagnostic {
                level: DiagnosticLevel::Debug.as_str(),
                message: format!("Could not resolve '{name}' as toolset: {error}"),
            }),
        }
    }
    served
}

#[must_use]
pub fn registry_serves(name: &str, servers: &[MCPServer], policy: &PrefixPolicy) -> bool {
    let requested = name.to_lowercase();
    servers.iter().any(|server| {
        server.fields.name.to_lowercase() == requested
            || iter_known_server_prefixes(server, policy)
                .iter()
                .any(|known| known.to_lowercase() == requested)
            || server
                .fields
                .access_groups
                .as_ref()
                .is_some_and(|groups| groups.iter().any(|group| group == name))
    })
}
