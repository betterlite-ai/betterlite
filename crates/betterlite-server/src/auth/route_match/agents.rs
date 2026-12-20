use betterlite_auth::route_match::classifier;
use betterlite_auth::route_match::templates::check_route_access;

use crate::api::a2a_discover::DISCOVER_PATH;

// The tool path converter keeps a slash, so an empty tool name reads /v1/tool//overrides.
const TOOL_ROUTE_PATTERNS: [&str; 1] = ["/v1/tool/{tool_name:path}"];

pub(super) fn admits(route: &str, method: &str) -> bool {
    check_route_access(route, &TOOL_ROUTE_PATTERNS)
        || classifier::is_mcp_discovery_route(route, Some(method))
        || route == DISCOVER_PATH
}
