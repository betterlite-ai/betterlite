use betterlite_server_spend::daily_activity_router::is_registered_path;

use crate::app::spend::finops;
use crate::cache_activity_routes::CACHE_ACTIVITY_PATH;
use crate::management::spend_facets::PATHS as SPEND_FACET_PATHS;
use crate::routes::organization_activity::ORGANIZATION_ACTIVITY_PATH;

pub(super) fn admits(route: &str) -> bool {
    SPEND_FACET_PATHS.contains(&route)
        || is_registered_path(route)
        || route == CACHE_ACTIVITY_PATH
        || route == ORGANIZATION_ACTIVITY_PATH
        || finops::PATHS.contains(&route)
}
