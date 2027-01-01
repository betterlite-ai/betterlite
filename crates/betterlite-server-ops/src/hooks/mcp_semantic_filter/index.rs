use async_trait::async_trait;
use betterlite_config::sections::settings::JsonValue;
use betterlite_openai::chat::ChatMessage;
use betterlite_server_mcp::mcp::semantic_filter::SemanticMCPToolFilter;
use betterlite_server_mcp::mcp::semantic_filter::tool::SemanticTool;
use serde::Deserialize;

use super::{SemanticFilterError, SemanticToolIndex};

mod tests;

// the hook's view of SemanticMCPToolFilter, which reads the request's messages and tools as JSON
pub struct FilterIndex {
    pub filter: SemanticMCPToolFilter,
}

// _extract_tool_info on an OpenAI function dict: the name, else empty, and the description, else the name
#[derive(Clone, Deserialize)]
pub struct JsonTool {
    #[serde(default)]
    name: String,
    #[serde(default)]
    description: Option<String>,
}

impl SemanticTool for JsonTool {
    fn name(&self) -> &str {
        &self.name
    }

    fn description(&self) -> String {
        self.description
            .clone()
            .unwrap_or_else(|| self.name.clone())
    }
}

#[async_trait]
impl SemanticToolIndex for FilterIndex {
    fn extract_user_query(&self, messages: &[JsonValue]) -> String {
        let parsed: Vec<ChatMessage> = messages
            .iter()
            .filter_map(|message| ChatMessage::deserialize(message).ok())
            .collect();
        self.filter.extract_user_query(&parsed)
    }

    async fn filter_tool_names(
        &self,
        query: &str,
        available: &[JsonValue],
    ) -> Result<Vec<String>, SemanticFilterError> {
        let mut tools = Vec::with_capacity(available.len());
        for tool in available {
            let read = JsonTool::deserialize(tool).map_err(|error| {
                SemanticFilterError::Failed(format!("an MCP tool could not be read: {error}"))
            })?;
            tools.push(read);
        }
        let kept = self
            .filter
            .filter_tools(query, &tools, None)
            .await
            .map_err(|error| SemanticFilterError::ContextWindow(error.to_string()))?;
        Ok(kept.into_iter().map(|tool| tool.name).collect())
    }

    async fn indexes_tool(&self, name: &str) -> bool {
        self.filter.indexes_tool(name).await
    }

    async fn is_ready(&self) -> bool {
        self.filter.status().await.router_built
    }
}
