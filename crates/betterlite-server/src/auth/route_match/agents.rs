use betterlite_auth::route_match::classifier;
use betterlite_auth::route_match::templates::check_route_access;
use betterlite_server_mcp::mcp_toolsets_and_sessions::{TOOLSET_DETAIL_PATH, TOOLSET_PATH};

use crate::api::a2a_discover::DISCOVER_PATH;
use crate::api::{mcp_rest_tool_execution::TOOLS_CALL_PATH, mcp_rest_tools::TOOLS_LIST_PATH};

// The tool path converter keeps a slash, so an empty tool name reads /v1/tool//overrides.
const TOOL_ROUTE_PATTERNS: [&str; 1] = ["/v1/tool/{tool_name:path}"];

const TOOLSET_ROUTES: [&str; 2] = [TOOLSET_PATH, TOOLSET_DETAIL_PATH];

// B4781's identity reads, which LiteLLM's agent management table leaves out; any method, so the router answers 405 as FastAPI does
const IDENTITY_ROUTES: [&str; 2] = [
    "/v1/agents/identity/providers",
    "/v1/agents/{agent_id}/identity",
];

pub(super) fn admits(route: &str, method: &str) -> bool {
    (route == "/v1/mcp/make_public" && method == "POST")
        || check_route_access(route, &IDENTITY_ROUTES)
        || matches!(
            (method, route),
            (
                "POST",
                "/mcp-rest/test/connection" | "/mcp-rest/test/tools/list" | TOOLS_CALL_PATH
            ) | ("GET", TOOLS_LIST_PATH)
        )
        || check_route_access(route, &TOOL_ROUTE_PATTERNS)
        || check_route_access(route, &TOOLSET_ROUTES)
        || classifier::is_mcp_discovery_route(route, Some(method))
        || route == DISCOVER_PATH
}
