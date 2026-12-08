use betterlite_mcp::registry::tool_owner::ToolOwners;
use betterlite_mcp::server_record::MCPServer;
use betterlite_mcp::server_utils::names::{add_server_prefix_to_name, known_tool_name_spellings};
use betterlite_mcp::server_utils::prefixes::{
    PrefixPolicy, get_server_prefix, iter_known_server_prefixes,
};
use betterlite_mcp::tools::schemas::McpTool;
use betterlite_mcp::wire_compat::result_conversion::{GatewayTool, InvalidTool, to_gateway_tool};

pub fn prefix_tools(
    tools: &[McpTool],
    server: &MCPServer,
    policy: &PrefixPolicy,
    add_prefix: bool,
    owners: &mut ToolOwners,
) -> Result<Vec<GatewayTool>, InvalidTool> {
    let prefix = get_server_prefix(server, policy);
    let known = iter_known_server_prefixes(server, policy);
    let mut result = Vec::with_capacity(tools.len());
    for tool in tools {
        let name = if add_prefix {
            add_server_prefix_to_name(&tool.name, &prefix, &policy.separator)
        } else {
            tool.name.clone()
        };
        result.push(to_gateway_tool(tool, &name)?);
        for spelling in known_tool_name_spellings(&tool.name, &known, &policy.separator) {
            owners.mapping.insert(spelling, prefix.clone());
        }
    }
    Ok(result)
}
