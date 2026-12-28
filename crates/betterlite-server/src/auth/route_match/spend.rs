use betterlite_auth::management_routes::GLOBAL_SPEND_TRACKING_ROUTES;
use betterlite_server_spend::daily_activity_router::is_registered_path;

use crate::app::spend::finops;
use crate::cache_activity_routes::CACHE_ACTIVITY_PATH;
use crate::management::spend_facets::PATHS as SPEND_FACET_PATHS;
use crate::routes::organization_activity::ORGANIZATION_ACTIVITY_PATH;
use crate::spend::capture_route::CAPTURE_RATE_PATH;

// LiteLLM registers these separately from its global spend permission list.
const ADDITIONAL_REPORTS: [&str; 6] = [
    "/global/activity/exceptions",
    "/global/activity/exceptions/deployment",
    "/global/all_end_users",
    "/global/spend/refresh",
    "/global/spend/reset",
    "/provider/budgets",
];

pub(super) fn admits(route: &str) -> bool {
    SPEND_FACET_PATHS.contains(&route)
        || route == CAPTURE_RATE_PATH
        || ADDITIONAL_REPORTS.contains(&route)
        || (route != "/global/predict/spend/logs" && GLOBAL_SPEND_TRACKING_ROUTES.contains(&route))
        || is_registered_path(route)
        || route == CACHE_ACTIVITY_PATH
        || route == ORGANIZATION_ACTIVITY_PATH
        || finops::PATHS.contains(&route)
}
