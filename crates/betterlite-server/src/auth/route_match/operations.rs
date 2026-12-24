use betterlite_auth::auxiliary_routes;

use crate::app::cache_secrets::routes::CACHE_PATHS;
use crate::app::edge::route_directory;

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
        || CACHE_PATHS.contains(&route)
}
