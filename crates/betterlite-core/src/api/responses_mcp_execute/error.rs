use crate::api::request_principal_metadata::error::RequestPrincipalMetadataError;
use std::io;
use tokio::time::error::Elapsed;

use crate::api::api_boundaries::ApiLimitError;
use crate::api::responses_mcp_tool_selection::ToolSelectionError;

#[derive(Debug, thiserror::Error)]
pub enum ExecuteError {
    #[error(transparent)]
    Limit(#[from] ApiLimitError),
    #[error(transparent)]
    Selection(#[from] ToolSelectionError),
    #[error("could not encode MCP logging metadata")]
    Metadata {
        #[source]
        source: serde_json::Error,
    },
    #[error(transparent)]
    Principal(#[from] RequestPrincipalMetadataError),
    #[error("tool arguments must be an object")]
    ArgumentType,
    #[error("the tool was not offered by an authorized server")]
    UnofferedTool,
    #[error("tool execution exceeded its deadline")]
    Timeout {
        #[source]
        source: Elapsed,
    },
    #[error("PII guardrail {guardrail} rejected entity {entity}")]
    Pii { guardrail: String, entity: String },
    #[error("guardrail {guardrail} rejected the tool call")]
    Guardrail { guardrail: String },
    #[error("MCP call failed with HTTP status {status}")]
    Http { status: u16 },
    #[error("MCP transport failed")]
    Transport {
        #[source]
        source: io::Error,
    },
    #[error("MCP logging failed")]
    Logging,
}

impl ExecuteError {
    pub(super) fn result_text(&self) -> String {
        match self {
            Self::Pii { guardrail, entity } => format!(
                "Tool call blocked: PII entity '{entity}' detected by guardrail '{guardrail}'. {self}"
            ),
            Self::Guardrail { guardrail } => {
                format!("Tool call blocked: Guardrail '{guardrail}' violation. {self}")
            }
            Self::Http { .. } => format!("Tool call failed: {self}"),
            Self::Metadata { .. }
            | Self::Principal(_)
            | Self::Limit(_)
            | Self::Selection(_)
            | Self::ArgumentType
            | Self::UnofferedTool
            | Self::Timeout { .. }
            | Self::Transport { .. }
            | Self::Logging => format!("Error executing tool: {self}"),
        }
    }
}
