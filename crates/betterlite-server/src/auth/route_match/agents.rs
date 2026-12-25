use betterlite_auth::route_match::classifier;
use betterlite_auth::route_match::templates::check_route_access;
use betterlite_server_mcp::mcp::server_admin::MAKE_PUBLIC_PATH;
use betterlite_server_mcp::mcp_toolsets_and_sessions::{TOOLSET_DETAIL_PATH, TOOLSET_PATH};

// The tool path converter keeps a slash, so an empty tool name reads /v1/tool//overrides.
const TOOL_ROUTE_PATTERNS: [&str; 1] = ["/v1/tool/{tool_name:path}"];

const TOOLSET_ROUTES: [&str; 2] = [TOOLSET_PATH, TOOLSET_DETAIL_PATH];

pub(super) fn admits(route: &str, method: &str) -> bool {
    check_route_access(route, &TOOL_ROUTE_PATTERNS)
        || check_route_access(route, &TOOLSET_ROUTES)
        || route == MAKE_PUBLIC_PATH
        || classifier::is_mcp_discovery_route(route, Some(method))
}
