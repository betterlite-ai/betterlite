use super::denial::ErrorDetail;
use crate::mcp::catalog_guard::types::MCPTool;
use betterlite_db::mcp_stored_contracts::pinned::MCPInfo;
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct RestTool {
    #[serde(flatten)]
    pub tool: MCPTool,
    #[serde(default)]
    pub mcp_info: Option<MCPInfo>,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(untagged)]
pub enum HttpDetail {
    Message(String),
    Error(ErrorDetail),
}
impl HttpDetail {
    #[must_use]
    pub fn message(&self) -> &str {
        match self {
            Self::Message(message) => message,
            Self::Error(detail) => &detail.error,
        }
    }
}

#[must_use]
pub fn session_id(headers: &[(String, String)]) -> Option<&str> {
    headers
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case("mcp-session-id"))
        .map(|(_, value)| value.as_str())
}
