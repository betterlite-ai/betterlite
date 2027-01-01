use betterlite_auth::auxiliary_routes;
use betterlite_auth::management_routes;
use betterlite_auth::organization_route_policy::role_check::ORGANIZATION_CREATE_ROUTE;
use betterlite_auth::route_match::templates::{
    RouteValue, check_route_access, route_matches_pattern,
};

use crate::app::admin::{config, prompts, roi, search_usage};
use crate::app::guardrails::routes::ADMIN_PATHS;
use crate::app::guardrails::usage;
use crate::app::guardrails::{policy_api, policy_mount, policy_tools, submit_mount};
use crate::app::management::KEYED_PATHS;
use crate::app::management::memory_sso::{MEMORY_ROUTES, SSO_ROUTES};
use crate::app::management::workflows::WORKFLOW_ROUTES;
use crate::app::pass_through;
use crate::routes::prompt_tools::CONVERT;
use crate::routes::team_models::{ADD_PATH, DELETE_PATH};
use crate::scim_placeholder_repair::{SCIM_PLACEHOLDER_MERGE_PATH, SCIM_PLACEHOLDERS_PATH};

// Customer writes and their end_user aliases, served by routes/customer_create and customer_update.
const CUSTOMER_WRITE_ROUTES: [&str; 10] = [
    "/customer/new",
    "/end_user/new",
    "/customer/block",
    "/end_user/block",
    "/customer/unblock",
    "/end_user/unblock",
    "/customer/update",
    "/end_user/update",
    "/customer/delete",
    "/end_user/delete",
];

// budget_management_endpoints registers all six; LiteLLM's route table names only the two GET paths
const BUDGET_ROUTES: [&str; 6] = [
    "/budget/new",
    "/budget/update",
    "/budget/info",
    "/budget/delete",
    "/budget/settings",
    "/budget/list",
];

// tag_management_endpoints registers all four; LiteLLM's route tables carry only the list and daily reads
const TAG_ROUTE_PATHS: [&str; 4] = ["/tag/new", "/tag/info", "/tag/update", "/tag/delete"];

// B813's UI team search is registered by its own router and absent from the shared route tables
const TEAM_FILTER_UI_PATH: &str = "/team/filter/ui";

// B2342's organization settings form patches through the v2 route; no route table carries the template
const ORGANIZATION_V2_PATCH_PATTERN: &str = "/v2/organization/{organization_id}";

// B1642's discovery routes and B1641's directory reads; the other SCIM methods share the resource paths
const SCIM_ROUTES: [&str; 11] = [
    "/scim/v2",
    "/scim/v2/",
    "/scim/v2/ResourceTypes",
    "/scim/v2/ResourceTypes/{resource_type_id}",
    "/scim/v2/Schemas",
    "/scim/v2/Schemas/{schema_id:path}",
    "/scim/v2/ServiceProviderConfig",
    "/scim/v2/Users",
    "/scim/v2/Users/{user_id}",
    "/scim/v2/Groups",
    "/scim/v2/Groups/{group_id}",
];
// LiteLLM registers placeholder repair separately from its shared management route table.
const SCIM_PLACEHOLDER_ROUTES: [&str; 2] = [SCIM_PLACEHOLDERS_PATH, SCIM_PLACEHOLDER_MERGE_PATH];

// The organization paths the dashboard pages request, including the v2 PATCH template
fn organization_route(route: &str) -> bool {
    route == ORGANIZATION_CREATE_ROUTE
        || check_route_access(route, management_routes::ORG_ADMIN_ONLY_ROUTES)
        || route_matches_pattern(&RouteValue::Text(route), ORGANIZATION_V2_PATCH_PATTERN)
}

pub(super) fn admits(route: &str) -> bool {
    check_route_access(route, &management_routes::management_routes())
        || check_route_access(route, auxiliary_routes::SELF_MANAGED_ROUTES)
        || check_route_access(route, &management_routes::admin_viewer_routes())
        || check_route_access(route, &ADMIN_PATHS)
        || check_route_access(route, &usage::PATHS)
        || check_route_access(route, &policy_api::PATHS)
        || check_route_access(route, &policy_tools::PATHS)
        || check_route_access(route, &submit_mount::PATHS)
        || (route.starts_with("/policies") && check_route_access(route, &policy_mount::PATHS))
        || KEYED_PATHS.contains(&route)
        || CUSTOMER_WRITE_ROUTES.contains(&route)
        || BUDGET_ROUTES.contains(&route)
        || TAG_ROUTE_PATHS.contains(&route)
        || route == TEAM_FILTER_UI_PATH
        || [ADD_PATH, DELETE_PATH].contains(&route)
        || check_route_access(route, &prompts::PATHS)
        || check_route_access(route, &search_usage::PATHS)
        || check_route_access(route, &roi::PATHS)
        || check_route_access(route, &config::PATHS)
        || check_route_access(route, &pass_through::PATHS)
        || route == CONVERT
        || super::credential_routes::methods(route).is_some()
        || check_route_access(route, &SCIM_ROUTES)
        || check_route_access(route, &SCIM_PLACEHOLDER_ROUTES)
        || organization_route(route)
        || check_route_access(route, &MEMORY_ROUTES)
        || check_route_access(route, &SSO_ROUTES)
        || check_route_access(route, &WORKFLOW_ROUTES)
}
