pub mod context;
pub mod conversation;
pub mod entry;
pub mod error;
pub mod seams;
pub mod service;
mod tests;
pub mod tools;

use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_models::decisions::Json;

use crate::api::messages_native_call::records::McpExpansionCall;
use crate::api::messages_native_execute::entry::{MessagesEntryResult, MessagesExecuteStream};
use crate::api::request_principal_metadata::PrincipalFacts;
use crate::api::responses_mcp_discovery::records::DiscoveryRequest;
use crate::api::responses_mcp_selection::records::{McpPermissionContext, SelectionDiagnostic};

// mcp_handler.py's MAX_MCP_TOOL_USE_ITERATIONS: the tool-use rounds one request may run before the last response is returned
pub const MAX_MCP_TOOL_USE_ITERATIONS: usize = 10;

// The request this slice expands, the auth context discovery exports, and B950's logging facts.
pub struct MessagesMcpInput {
    pub call: McpExpansionCall,
    pub discovery: DiscoveryRequest<UserAPIKeyAuth>,
    pub permission_context: Option<McpPermissionContext>,
    pub principal: PrincipalFacts,
    pub proxy_logging: bool,
    pub key_header_name: Option<String>,
    pub upstream_header_names: Vec<String>,
}

pub enum MessagesMcpBody {
    Response(Json),
    Stream(Box<dyn MessagesExecuteStream>),
}

pub struct MessagesMcpResult {
    pub body: MessagesMcpBody,
    pub diagnostics: Vec<SelectionDiagnostic>,
}

impl MessagesMcpResult {
    // the composer switches on the entry result, not on this slice's body
    #[must_use]
    pub fn into_entry(self) -> MessagesEntryResult {
        match self.body {
            MessagesMcpBody::Response(response) => MessagesEntryResult::Response(response),
            MessagesMcpBody::Stream(stream) => MessagesEntryResult::Stream(stream),
        }
    }
}
