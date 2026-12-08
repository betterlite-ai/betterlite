use betterlite_mcp::server_record::MCPServer;
use betterlite_oracle_helper_api::error::OrHelperError as _;
use betterlite_oracle_helper_api::helper::{Helper, HelperResult};
use betterlite_server::api::mcp_rest_tools::enrich::enrich_tools;
use betterlite_server_mcp::mcp::catalog_guard::types::MCPTool;
use serde::Deserialize;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Input {
    server: MCPServer,
    tools: Vec<MCPTool>,
}

pub(crate) struct Op;

impl Helper for Op {
    type Input = Input;

    fn run(input: &Self::Input) -> HelperResult {
        serde_json::to_value(enrich_tools(&input.tools, &input.server).or_value_error()?)
            .or_config_error()
    }
}
