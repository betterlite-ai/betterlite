use betterlite_server_spend::daily_activity_router::is_registered_path;

use crate::cache_activity_routes::CACHE_ACTIVITY_PATH;
use crate::management::spend_facets::PATHS as SPEND_FACET_PATHS;
use crate::routes::organization_activity::ORGANIZATION_ACTIVITY_PATH;
use crate::spend::capture_route::CAPTURE_RATE_PATH;

pub(super) fn admits(route: &str) -> bool {
    SPEND_FACET_PATHS.contains(&route)
        || route == CAPTURE_RATE_PATH
        || is_registered_path(route)
        || route == CACHE_ACTIVITY_PATH
        || route == ORGANIZATION_ACTIVITY_PATH
}
