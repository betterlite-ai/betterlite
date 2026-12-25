use betterlite_auth::auxiliary_routes;
use betterlite_auth::route_match::templates::check_route_access;

use crate::app::edge::lens::ADMIN_PATHS as LENS_PATHS;
use crate::app::edge::route_directory;
use crate::tracing_routes::router::ROUTE_PATTERNS as TRACE_ROUTES;

// The diagnostics keep the master-key check and only need admitting past the route table
const AUTHENTICATED_HEALTH_PATHS: [&str; 5] = [
    "/health/readiness/details",
    "/health/backlog",
    "/health/license",
    "/settings",
    "/active/callbacks",
];

// /debug/report authenticates like every route; its handler keeps LiteLLM's proxy admin check
const DEBUG_REPORT_PATH: &str = "/debug/report";

pub(super) fn admits(route: &str) -> bool {
    auxiliary_routes::INFO_ROUTES.contains(&route)
        || AUTHENTICATED_HEALTH_PATHS.contains(&route)
        || route == DEBUG_REPORT_PATH
        || route == route_directory::PATH
        || route == super::CALLBACK_LOGS_PATH
        // LiteLLM's native-route table lists the trace paths exactly, so a trace or span id needs its pattern
        || check_route_access(route, &TRACE_ROUTES)
        || check_route_access(route, &LENS_PATHS)
}
