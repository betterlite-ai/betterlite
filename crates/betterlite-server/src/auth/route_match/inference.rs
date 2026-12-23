use betterlite_auth::route_match::classifier;
use betterlite_auth::route_match::templates::{RouteValue, check_route_access};

use crate::api::eval_run_lifecycle_routes::RUN_PATH;
use crate::api::messages_token_route::EVENT_LOGGING_PATH;
use crate::api::video_character_routes::LOOKUPS;

const RESOURCE_ROUTE_PATTERNS: [&str; 5] = [
    "/models/{model_id}",
    "/v1/models/{model_id}",
    "/files/{file_id:path}",
    "/v1/files/{file_id:path}",
    "/{provider}/v1/files/{file_id:path}",
];

// LiteLLM mounts evals separately from its OpenAI permission table.
const EVAL_ROUTES: [&str; 5] = [
    "/v1/evals",
    "/v1/evals/{eval_id}",
    "/v1/evals/{eval_id}/cancel",
    "/v1/evals/{eval_id}/runs",
    RUN_PATH,
];

pub(super) fn admits(route: &str, method: &str) -> bool {
    classifier::is_llm_api_route(&RouteValue::Text(route))
        || check_route_access(route, &RESOURCE_ROUTE_PATTERNS)
        || check_route_access(route, &LOOKUPS)
        || check_route_access(route, &EVAL_ROUTES)
        || super::vector_route(route, method)
        || route == EVENT_LOGGING_PATH
}
