use std::collections::BTreeMap;

use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::responses_mcp_discovery::records::{
    DiscoveryRequest, DiscoverySettings, ResponsesMcpDiscoveryInput, ResponsesMcpDiscoveryResult,
};
use betterlite_core::api::responses_mcp_discovery::service::ResponsesMcpDiscovery;
use betterlite_core::api::responses_mcp_selection::tools::McpToolConfig;
use betterlite_mcp::server_record::MCPServer;
use betterlite_mcp::tools::schemas::McpTool;
use betterlite_oracle_helper_api::error::OrHelperError as _;
use betterlite_oracle_helper_api::helper::{Helper, HelperResult};
use serde::Deserialize;
use tokio::runtime::Builder;

use self::fakes::{CaseAuth, FakeListing, FakePermissions, FakeRegistry};

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Input {
    settings: DiscoverySettings,
    request: DiscoveryRequest<CaseAuth>,
    #[serde(default)]
    servers: Vec<MCPServer>,
    #[serde(default)]
    database: bool,
    #[serde(default)]
    toolset_errors: BTreeMap<String, String>,
    #[serde(default)]
    tools: Vec<McpToolConfig>,
    #[serde(default)]
    gateway_tools: Vec<McpToolConfig>,
    #[serde(default)]
    fetched_tools: Vec<McpTool>,
    #[serde(default)]
    allowed_server_ids: Vec<String>,
}

pub(super) type Discovery = ResponsesMcpDiscovery<FakeListing, FakePermissions, FakeRegistry>;
pub(super) type DiscoveryResult = ResponsesMcpDiscoveryResult<CaseAuth>;

pub(crate) struct Op;

impl Helper for Op {
    type Input = Input;

    fn run(input: &Self::Input) -> HelperResult {
        let runtime = Builder::new_current_thread()
            .enable_all()
            .build()
            .or_value_error()?;
        let service = ResponsesMcpDiscovery::new(
            FakeListing::new(input),
            FakePermissions,
            FakeRegistry::new(&input.servers),
            input.settings.clone(),
            ApiLimits::default(),
        );
        let request = ResponsesMcpDiscoveryInput {
            request: input.request.clone(),
            tools: input.tools.clone(),
            gateway_tools: input.gateway_tools.clone(),
            permission_context: None,
        };
        let result = runtime
            .block_on(service.discover(&request))
            .or_value_error()?;
        Ok(serde_json::to_value(views::answer(&service, &result)).or_value_error()?)
    }
}

mod fakes;
mod tests;
mod views;
