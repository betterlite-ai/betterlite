use betterlite_core::api::chat_mcp_plans::ChatMcpPlanError;
use betterlite_core::api::responses_mcp_discovery::error::ResponsesMcpDiscoveryError;
use betterlite_core::dispatch::error::DispatchError;

use crate::completion_call::error::CompletionCallError;

use super::service::McpServiceError;

pub(super) fn plan_error(error: ChatMcpPlanError<McpServiceError>) -> CompletionCallError {
    if let ChatMcpPlanError::Discovery(
        ResponsesMcpDiscoveryError::Listing(McpServiceError::Denied(names))
        | ResponsesMcpDiscoveryError::AllowedServers(McpServiceError::Denied(names)),
    ) = &error
    {
        return denied(names);
    }
    CompletionCallError::McpPlan(Box::new(error))
}

fn denied(names: &str) -> CompletionCallError {
    CompletionCallError::Dispatch(DispatchError::Rejected {
        status: 403,
        error_type: "permission_error".to_owned(),
        param: None,
        code: "403".to_owned(),
        message: format!("The key is not allowed to access the requested MCP servers: {names}"),
    })
}
