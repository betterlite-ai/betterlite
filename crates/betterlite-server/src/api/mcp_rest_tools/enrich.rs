use std::collections::BTreeMap;

use betterlite_db::mcp_stored_contracts::JsonValue;
use betterlite_mcp::server_record::MCPServer;

use crate::mcp::catalog_guard::types::MCPTool;

use super::error::ToolListError;
use super::types::ToolResponseObject;

pub fn enrich_tools(
    tools: &[MCPTool],
    server: &MCPServer,
) -> Result<Vec<ToolResponseObject>, ToolListError> {
    let mcp_info = enriched_mcp_info(server)?;
    Ok(tools
        .iter()
        .map(|tool| ToolResponseObject {
            name: tool.name.clone(),
            title: None,
            description: tool.description.clone(),
            input_schema: tool.input_schema.clone(),
            execution: None,
            output_schema: None,
            icons: None,
            annotations: None,
            meta: None,
            mcp_info: mcp_info.clone(),
        })
        .collect())
}

// _create_tool_response_objects: server.mcp_info plus server_id and alias, alias kept as null
fn enriched_mcp_info(server: &MCPServer) -> Result<BTreeMap<String, JsonValue>, ToolListError> {
    let mut info = match server.fields.mcp_info.as_ref() {
        Some(stored) => serde_json::to_string(stored)
            .and_then(|text| serde_json::from_str::<BTreeMap<String, JsonValue>>(&text))?,
        None => BTreeMap::new(),
    };
    info.insert(
        "server_id".to_owned(),
        JsonValue::String(server.fields.server_id.clone()),
    );
    info.insert(
        "alias".to_owned(),
        server
            .fields
            .alias
            .clone()
            .map_or(JsonValue::Null, JsonValue::String),
    );
    Ok(info)
}
