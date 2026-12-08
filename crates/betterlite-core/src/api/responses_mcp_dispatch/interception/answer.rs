use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;

use crate::api::responses_create::bridge::{Created, StampedResponse};
use crate::api::responses_file_search_loop::ResponsesFileSearchLoopResult;
use crate::api::responses_mcp_discovery::records::ResponsesMcpDiscoveryResult;
use crate::api::responses_mcp_dispatch::records::DispatchDiscovery;

pub(super) fn discovery_input(
    discovered: ResponsesMcpDiscoveryResult<UserAPIKeyAuth>,
) -> DispatchDiscovery {
    DispatchDiscovery {
        context: discovered.context,
        tools: discovered.tools,
        tool_server_map: discovered.tool_server_map,
    }
}

// emulated_handler.py returns a ResponsesAPIResponse with the loop's hidden params (L616-L629)
pub(super) fn file_search_answer(found: ResponsesFileSearchLoopResult) -> Created<()> {
    Created::Responses(Box::new(StampedResponse {
        response: found.response,
        hidden: found.hidden_params,
    }))
}
