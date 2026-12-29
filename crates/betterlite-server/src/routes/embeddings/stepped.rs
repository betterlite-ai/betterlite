use std::mem;
use std::sync::Arc;
use std::time::Instant;

use axum::Json;
use axum::http::request::Parts;
use axum::response::{IntoResponse as _, Response};
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::operation::embedding::route_error;
use betterlite_core::routes::CallType;
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_openai::embedding::{EmbeddingInput, EmbeddingRequest};
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_provider::provider::Provider;
use betterlite_provider::provider::embedding::Adapter;
use betterlite_redact::secret::Redactor;
use serde::Deserialize as _;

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
use crate::routing::router_weights::strip_untrusted_root_controls;
use crate::state::ServerState;

use super::cached::{Logged, Served, embedding_attempt};
use super::failed::{pre_call_failed, step_failure};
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
    mut request: StepRequest<'_>,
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
    if let Some(texts) = decoded_input(server, &request.data) {
        request.data.insert("input".to_owned(), texts);
    }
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

fn decoded_input(server: &ServerState, data: &JsonMap) -> Option<JsonValue> {
    let input = data.get("input")?;
    input.as_array()?.first()?.as_array()?;
    let model = data.get("model")?.as_str()?;
    let executor = &server.executor;
    let costs = &executor.model_cost;
    let adapter = if let Some(router) = server.shared.router.get() {
        let (view, indexes) = (router.catalog_snapshot(), router.indexes_snapshot());
        let row = router
            .catalog_queries(&view, &indexes)
            .lookup
            .deployment_by_group_name(model)
            .ok()??;
        read_through::spec_adapter(row, costs)?
    } else {
        let row = executor
            .deployments
            .iter()
            .find(|row| row.model_group == model)?;
        Adapter::select(row, costs)?.0
    };
    if matches!(adapter, Adapter::Foundry) {
        return None;
    }
    let EmbeddingInput::TokenLists(tokens) = EmbeddingInput::deserialize(input).ok()? else {
        return None;
    };
    let runtime = server.anthropic_runtime.runtime.as_deref().ok()?;
    let texts = tokens
        .iter()
        .map(|ids| runtime.engine.decode(ids).map(JsonValue::String));
    Some(JsonValue::Array(texts.collect::<Result<_, _>>().ok()?))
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
    let step = (&request.server, &hooked);
    let route = read_through::selected(&mut bound, model, caller, step, &call_id);
    let deployment = match Box::pin(route).await {
        Ok(deployment) => deployment,
        Err(reply) => return reply,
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
