use betterlite_auth::route_match::templates::{RouteValue, route_matches_pattern};

use crate::app::admin;
use crate::auto_router_read_api::READ_PATHS;
use crate::router_settings::ROUTE_PATHS;
use crate::routes::model_public_settings::{MAKE_PUBLIC_PATH, USEFUL_LINKS_PATH};
use crate::shadow_eval_results::SHADOW_EVAL_ROUTES;

// LiteLLM serves both writes from its management endpoints but lists neither path in management_routes
const MODEL_BLOCK_ROUTES: [&str; 2] = ["/model/block", "/model/unblock"];
// model_deprecations serves both spellings, and no admitted table carries either
const MODEL_DEPRECATION_ROUTES: [&str; 2] = ["/model/deprecations", "/v1/model/deprecations"];

pub(super) fn admits(route: &str) -> bool {
    route == MAKE_PUBLIC_PATH
        || route == USEFUL_LINKS_PATH
        || MODEL_BLOCK_ROUTES.contains(&route)
        || MODEL_DEPRECATION_ROUTES.contains(&route)
        || ROUTE_PATHS.contains(&route)
        || READ_PATHS.contains(&route)
        || admin::models::PATHS.contains(&route)
        || SHADOW_EVAL_ROUTES
            .iter()
            .any(|pattern| route_matches_pattern(&RouteValue::Text(route), pattern))
}
