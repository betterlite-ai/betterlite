use std::sync::Arc;
use std::time::Instant;
use std::{mem, ptr::addr_eq};

use axum::Json;
use axum::http::request::Parts;
use axum::response::{IntoResponse as _, Response};
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::operation::embedding::route_error;
use betterlite_core::routes::CallType;
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_openai::chat::execution::ChatError;
use betterlite_openai::embedding::EmbeddingRequest;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_provider::provider::Provider;
use betterlite_redact::secret::Redactor;

use crate::api::request_intake::IntakeCaller;
use crate::app::inference::pre_call::pre_call_step;
use crate::app::inference::success_logging::SuccessExit;
use crate::pre_call::route_type::RouteType;
use crate::pre_call::step_port::{PreCallInput, PreCallOutput};
use crate::routes::chat::call_hooks::failure::{
    RaisedAt, exception, exception_response, hook_exception,
};
use crate::routes::chat::call_hooks::{RouteCall, RouteHooks};
use crate::routes::chat::headers::success_headers;
use crate::routes::chat::provider_fields::provider_body;
use crate::routing::router_weights::scope;
use crate::routing::router_weights::strip_untrusted_root_controls;
use crate::server::chat_setup::entry::RowError;
use crate::state::ServerState;

use super::cached::{Logged, Served, embedding_attempt};
use super::failed::{pre_call_failed, step_failure};
use super::{Dispatch, NoRules, TracingCallLog, vertex::Bound};
use super::{EmbeddingState, StepParts, execute, internal_message, read_through, render};

pub(super) struct StepRequest<'req> {
    pub(super) server: Arc<ServerState>,
    pub(super) parts: &'req Parts,
    pub(super) path_model: Option<String>,
    pub(super) data: JsonMap,
    pub(super) started: Instant,
}

pub(super) async fn stepped_embedding(
    state: &EmbeddingState,
    request: StepRequest<'_>,
    caller: &IntakeCaller,
) -> Response {
    let server = &request.server;
    let include = server
        .config
        .sections
        .error_body_call_id
        .include_call_id_in_error_body;
    let hooks = match RouteHooks::new(server, caller, CallType::Aembedding) {
        Ok(hooks) => hooks,
        Err(error) => return exception_response(&exception(error.to_string(), 500), None, include),
    };
    let step = state
        .step
        .get_or_init(|| async { pre_call_step(server) })
        .await;
    let input = PreCallInput {
        data: request.data.clone(),
        request: request.parts,
        key: &hooks.key,
        route_type: RouteType::Embedding,
        version: None,
        model: request.path_model.as_deref(),
        skip_guardrails: false,
    };
    let outcome = step.pre_call(input).await;
    match outcome {
        Ok(output) => Box::pin(routed_embedding(state, request, hooks, output, caller)).await,
        Err(error) => Box::pin(pre_call_failed(state, error, &hooks.key, server)).await,
    }
}

pub(super) fn adapter_group(server: &ServerState, model: Option<&str>) -> bool {
    let groups = &server.embeddings.groups;
    let name = model.unwrap_or("None");
    let settings = &server.config.sections;
    let aliases = &settings.deployment_catalog.model_group_alias;
    let teams = &settings.model_info_v1.deployments;
    !groups.is_empty()
        && (groups.contains_key(name)
            || aliases.contains_key(name)
            || teams
                .iter()
                .any(|row| row.team_public_model_name.as_deref() == Some(name)))
}

async fn selected(
    state: &mut EmbeddingState,
    server: &Arc<ServerState>,
    model: Option<&str>,
    caller: &IntakeCaller,
    call_id: &str,
) -> Result<ChatDeployment, Box<Response>> {
    let embeddings = &server.embeddings;
    let rows = &embeddings.executor;
    if adapter_group(server, model) {
        let selection = scope(caller, model).await.pick(rows);
        if let Ok(row) = selection
            && let Some(index) = rows.deployments.iter().position(|item| addr_eq(item, row))
        {
            if embeddings.rows.get(index).is_some_and(Option::is_some) {
                let log = Arc::new(TracingCallLog);
                state.dispatch = Arc::new(Dispatch::new(vec![row.clone()], Arc::new(NoRules), log));
                state.calls = Arc::new(Bound(Arc::clone(server), index));
            }
            return Ok(row.clone());
        }
        if let Err(ChatError::UnknownModel { model: group }) = selection
            && let Some(errors) = embeddings.groups.get(&group)
        {
            state.executor = Arc::clone(rows);
            if let Some(source) = errors.first() {
                let message = match source {
                    RowError::Encode(_) => "the embedding deployment could not be decoded",
                    RowError::Section(_) => "the embedding deployment settings are invalid",
                    RowError::Setup(_) => "the embedding deployment could not be resolved",
                };
                let error = internal_message(message, call_id, None, &rows.redactor);
                return Err(Box::new(error));
            }
        }
    }
    read_through::route(state, model, caller)
        .await
        .map_err(|missing| Box::new(read_through::not_found_response(missing, call_id)))
}

// the typed request read from the step's data, so hook edits reach the provider, routed on the model the step hands back
async fn routed_embedding(
    state: &EmbeddingState,
    request: StepRequest<'_>,
    hooks: RouteHooks,
    output: PreCallOutput,
    caller: &IntakeCaller,
) -> Response {
    let config = &request.server.config.sections.error_body_call_id;
    let (call_id, hooked) = hooks.attach(output);
    let redactor = &state.executor.redactor;
    let fields = provider_body(&request.data, &hooked.data, ["mock_delay", "mock_timeout"]);
    let encoded = match serde_json::to_vec(&fields) {
        Ok(encoded) => encoded,
        Err(error) => return internal_message(&error.to_string(), &call_id, None, redactor),
    };
    let mut parsed = match EmbeddingRequest::parse(&encoded) {
        Ok(parsed) => parsed,
        Err(error) => return render(route_error(&error, redactor), &call_id, None, None),
    };
    strip_untrusted_root_controls(&mut parsed.passthrough);
    let model = hooked.data.get("model").and_then(JsonValue::as_str);
    let mut bound = state.clone();
    let deployment = match selected(&mut bound, &request.server, model, caller, &call_id).await {
        Ok(deployment) => deployment,
        Err(response) => return *response,
    };
    let logging = Some(&hooked.logging);
    let exit = match SuccessExit::for_step(&request.server, logging, false).await {
        Ok(exit) => exit,
        Err(error) => return internal_message(&error.to_string(), &call_id, None, redactor),
    };
    let failure = match step_failure(state, &request.server).await {
        Ok(failure) => Some(failure),
        Err(error) => return internal_message(&error.to_string(), &call_id, None, redactor),
    };
    let attempt = embedding_attempt(state, &request.server, &deployment, &hooked.data).await;
    let call = RouteCall {
        id: &call_id,
        started: request.started,
        include_call_id: config.include_call_id_in_error_body,
        stepped: Some(hooked),
        exit,
    };
    let parts = StepParts { attempt, failure };
    execute(&bound, parsed, &deployment, call, parts).await
}

// the embedding answer under the model the client named; a stepped request's body is what post_call_success_hook hands back
pub(super) async fn answered(
    served: Served,
    requested: Option<String>,
    deployment: &ChatDeployment,
    call: RouteCall<'_>,
    redactor: &Redactor,
) -> Response {
    let mut result = served.answer;
    // common_request_processing._override_openai_response_model answers the model the client named, whichever path answered
    if let Some(model) = requested {
        result.response.model = model;
    }
    let elapsed = call.started.elapsed();
    let foundry = Provider::slug(deployment) == "azure_ai";
    let projected = foundry.then(|| mem::take(&mut result.upstream_headers));
    let upstream = &result.upstream_headers;
    let mut headers = success_headers(upstream, deployment, call.id, result.upstream_time, elapsed);
    headers.extend(projected.unwrap_or_default());
    let (Some(mut step), Some(exit)) = (call.stepped, call.exit) else {
        return (headers, Json(result.response)).into_response();
    };
    let body = match serde_json::to_value(&result.response) {
        Ok(body) => body,
        Err(error) => return internal_message(&error.to_string(), call.id, None, redactor),
    };
    let hit = matches!(served.logged, Logged::CacheHit);
    let reply = match served.logged.reply(&body, step.answered_at) {
        Ok(reply) => reply,
        Err(error) => return internal_message(&error.to_string(), call.id, None, redactor),
    };
    let logging = Arc::clone(&step.logging);
    let post_call = step.post_call(body, &mut headers);
    let outcome = if hit {
        // the hit's log is queued at once, ahead of the post-call hook, so a deferring guardrail never holds it
        exit.log_full_reply(&logging, reply);
        post_call.await
    } else {
        exit.log_around_hook(&logging, reply, post_call).await
    };
    match outcome {
        Ok(hooked) => (headers, Json(hooked)).into_response(),
        Err(error) => {
            let raised = hook_exception(error, RaisedAt::Handler);
            exception_response(&raised, Some(call.id), call.include_call_id)
        }
    }
}
