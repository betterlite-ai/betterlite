use crate::auth::auth_route_patterns::{AuthSettings, stage};
use crate::routes::embeddings::routed::alias;
use crate::server::filter::{ComponentRoutes, keeps_route};
use crate::state::ServerState;
use axum::extract::Request;
use axum::middleware::{Next, from_fn_with_state};
use axum::response::Response;
use axum::routing::{MethodRouter, post};
use betterlite_auth::route_match::classifier;
use betterlite_auth::route_match::templates::{RouteValue, check_route_access};
use opentelemetry::{Context, context::FutureExt as _};
use std::sync::Arc;
use tower::ServiceExt as _;

use crate::api::eval_run_lifecycle_routes::RUN_PATH;
use crate::api::file_read_route::PROVIDER_FILES_PATH;
use crate::api::messages_token_route::EVENT_LOGGING_PATH;
use crate::api::video_character_routes::LOOKUPS;
use crate::app::inference::provider_chat_step::ModelAliases;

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

pub(super) async fn serve(request: Request, next: Next, route: &str) -> Response {
    let Some(handler) = model_alias(&request, route) else {
        return super::admit_route(request, next, route).await;
    };
    let Ok(answer) = handler.oneshot(super::mark_admitted(request)).await;
    answer
}

// Axum only accepts a catch-all at the end of a template, so match the endpoint from the right.
fn model_alias(request: &Request, route: &str) -> Option<MethodRouter> {
    let prefix = ["/engines/", "/openai/deployments/"]
        .into_iter()
        .find(|prefix| route.starts_with(*prefix))?;
    let (model, endpoint) = route.strip_prefix(prefix)?.rsplit_once('/')?;
    if !model.contains('/') || route.ends_with("/chat/completions") {
        return None;
    }
    let embedding = match endpoint {
        "embeddings" => true,
        "completions" => false,
        _ => return None,
    };
    if let Some(routes) = request.extensions().get::<ComponentRoutes>()
        && !keeps_route(&format!("{prefix}{{model}}/{endpoint}"), *routes)
    {
        return None;
    }
    let server = request.extensions().get::<Arc<ServerState>>()?;
    let auth = AuthSettings {
        master_key: server.config.general_settings.master_key.clone(),
        routes: server.config.sections.auth_route_patterns.clone(),
    };
    let handler = post(alias).with_state((Arc::clone(server), model.to_owned(), embedding));
    Some(handler.layer(from_fn_with_state(auth, stage)))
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
