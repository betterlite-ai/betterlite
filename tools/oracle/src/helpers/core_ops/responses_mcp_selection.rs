use std::collections::BTreeMap;
use std::sync::{Mutex, PoisonError};

use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::responses_mcp_selection::records::{
    McpPermissionContext, ParentRequest, ResponsesMcpSelectionInput, SelectionSettings,
};
use betterlite_core::api::responses_mcp_selection::selection::ResponsesMcpSelection;
use betterlite_core::api::responses_mcp_selection::tools::McpToolConfig;
use betterlite_mcp::server_record::MCPServer;
use betterlite_mcp::tools::schemas::McpTool;
use betterlite_oracle_helper_api::error::OrHelperError as _;
use betterlite_oracle_helper_api::helper::{Helper, HelperResult};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::runtime::Builder;

use self::fakes::{FakeCatalog, FakePermissions, FakeRegistry};

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Input {
    #[serde(default)]
    settings: SelectionSettings,
    #[serde(default)]
    servers: Vec<MCPServer>,
    #[serde(default)]
    database: bool,
    #[serde(default)]
    toolset_found: Vec<String>,
    #[serde(default)]
    toolset_errors: BTreeMap<String, String>,
    #[serde(default)]
    permissions: BTreeMap<String, Vec<String>>,
    #[serde(default)]
    permission_error: Option<String>,
    #[serde(default)]
    tools: Vec<McpToolConfig>,
    #[serde(default)]
    fetched_tools: Vec<McpTool>,
    #[serde(default)]
    allowed_servers: Vec<String>,
    #[serde(default)]
    resolved_toolset_ids: Vec<String>,
    #[serde(default)]
    resolved_mcp_servers: Vec<String>,
    #[serde(default)]
    permission_context: Option<McpPermissionContext>,
    #[serde(default)]
    parent_request: Option<ParentRequest>,
}

pub(crate) struct Op;

impl Helper for Op {
    type Input = Input;

    fn run(input: &Self::Input) -> HelperResult {
        let service = ResponsesMcpSelection {
            registry: FakeRegistry {
                servers: input.servers.clone(),
                reads: Mutex::new(0),
            },
            toolsets: FakeCatalog {
                database: input.database,
                found: input.toolset_found.clone(),
                errors: input.toolset_errors.clone(),
                lookups: Mutex::new(Vec::new()),
            },
            permissions: FakePermissions {
                permissions: input.permissions.clone(),
                error: input.permission_error.clone(),
                database: input.database,
            },
            settings: input.settings.clone(),
            limits: ApiLimits::default(),
        };
        let selection = ResponsesMcpSelectionInput {
            tools: input.tools.clone(),
            fetched_tools: input.fetched_tools.clone(),
            allowed_servers: input.allowed_servers.clone(),
            resolved_toolset_ids: input.resolved_toolset_ids.clone(),
            resolved_mcp_servers: input.resolved_mcp_servers.clone(),
            permission_context: input.permission_context.clone(),
            parent_request: input.parent_request.clone(),
        };
        let runtime = Builder::new_current_thread()
            .enable_all()
            .build()
            .or_value_error()?;
        let result = runtime
            .block_on(service.select(&selection))
            .or_value_error()?;
        let value: Value = serde_json::to_value(&result).or_value_error()?;
        Ok(json!({
            "result": value,
            "registry_reads": *service.registry.reads.lock().unwrap_or_else(PoisonError::into_inner),
            "toolset_lookups": service.toolsets.lookups(),
        }))
    }
}

mod fakes;
mod tests;
