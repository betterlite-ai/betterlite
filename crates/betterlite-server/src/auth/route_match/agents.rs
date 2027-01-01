use axum::http::{Method, header::ALLOW};
use axum::response::{IntoResponse as _, Response};
use betterlite_auth::route_match::classifier;
use betterlite_auth::route_match::templates::check_route_access;
use betterlite_server_mcp::agent_endpoints::a2a_routes::{
    CARD_PATH, INVOKE_PATH, LEGACY_CARD_PATH, SEND_PATH, V1_SEND_PATH,
};
use betterlite_server_mcp::mcp_toolsets_and_sessions::{TOOLSET_DETAIL_PATH, TOOLSET_PATH};

use crate::api::a2a_discover::DISCOVER_PATH;
use crate::api::vector_file_routes::failure::detail_response;
use crate::api::{mcp_rest_tool_execution::TOOLS_CALL_PATH, mcp_rest_tools::TOOLS_LIST_PATH};
use crate::app::mcp::user_routes;

// The tool path converter keeps a slash, so an empty tool name reads /v1/tool//overrides.
const TOOL_ROUTE_PATTERNS: [&str; 1] = ["/v1/tool/{tool_name:path}"];

pub(super) const A2A_PATHS: [&str; 5] = [
    CARD_PATH,
    LEGACY_CARD_PATH,
    INVOKE_PATH,
    SEND_PATH,
    V1_SEND_PATH,
];

const TOOLSET_ROUTES: [&str; 2] = [TOOLSET_PATH, TOOLSET_DETAIL_PATH];

// B4781's identity reads, which LiteLLM's agent management table leaves out
const IDENTITY_ROUTES: [&str; 2] = [
    "/v1/agents/identity/providers",
    "/v1/agents/{agent_id}/identity",
];

// FastAPI registers the identity reads and per-user MCP lists for GET alone, so HEAD also gets a 405.
pub(super) fn method_error(route: &str, method: &Method) -> Option<Response> {
    let get_only =
        check_route_access(route, &IDENTITY_ROUTES) || user_routes::LIST_PATHS.contains(&route);
    if *method == Method::GET || !get_only {
        return None;
    }
    let response = detail_response(405, "Method Not Allowed");
    Some(([(ALLOW, "GET")], response).into_response())
}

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
        || (method == "GET" && user_routes::LIST_PATHS.contains(&route))
        || check_route_access(route, &TOOL_ROUTE_PATTERNS)
        || check_route_access(route, &TOOLSET_ROUTES)
        || classifier::is_mcp_discovery_route(route, Some(method))
        || route == DISCOVER_PATH
}
