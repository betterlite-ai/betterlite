use std::sync::Arc;

use axum::extract::Request;
use axum::middleware::Next;
use axum::response::Response;
use betterlite_auth::route_match::classifier;
use betterlite_auth::route_match::templates::{RouteValue, check_route_access};
use opentelemetry::{Context, context::FutureExt as _};

use crate::api::eval_run_lifecycle_routes::RUN_PATH;
use crate::api::file_read_route::PROVIDER_FILES_PATH;
use crate::api::messages_token_route::EVENT_LOGGING_PATH;
use crate::api::video_character_routes::LOOKUPS;
use crate::app::inference::provider_chat_step::ModelAliases;
use crate::state::ServerState;

const RESOURCE_ROUTE_PATTERNS: [&str; 6] = [
    "/models/{model_id}",
    "/v1/models/{model_id}",
    "/files/{file_id:path}",
    "/v1/files/{file_id:path}",
    PROVIDER_FILES_PATH,
    "/{provider}/v1/files/{file_id:path}",
];

// openai_routes names the fine-tuning collection and the cancel path but not a job id, which the retrieve route serves
const FINE_TUNING_JOB_ROUTES: [&str; 2] = [
    "/fine_tuning/jobs/{fine_tuning_job_id}",
    "/v1/fine_tuning/jobs/{fine_tuning_job_id}",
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
        || check_route_access(route, &FINE_TUNING_JOB_ROUTES)
        || super::vector_route(route, method)
        || route == EVENT_LOGGING_PATH
}

// Keep the proxy's alias map separate from caller-controlled request fields and key-specific aliases.
pub(super) async fn dispatch(request: Request, next: Next, route: &str) -> Response {
    let server = request.extensions().get::<Arc<ServerState>>();
    if let Some(state) = server
        && !state.config.sections.pre_call.model_alias_map.is_empty()
        && classifier::is_llm_api_route(&RouteValue::Text(route))
    {
        let aliases = ModelAliases(state.config.sections.pre_call.model_alias_map.clone());
        let context = Context::current_with_value(aliases);
        return next.run(request).with_context(context).await;
    }
    next.run(request).await
}
