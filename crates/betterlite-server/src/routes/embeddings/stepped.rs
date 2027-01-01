use std::mem;
use std::sync::Arc;
use std::time::Instant;

use axum::Json;
use axum::http::{HeaderMap, request::Parts};
use axum::response::{IntoResponse as _, Response};
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::operation::embedding::{WireResponse, route_error};
use betterlite_core::routes::CallType;
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_openai::embedding::EmbeddingRequest;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_provider::provider::Provider;
use betterlite_redact::secret::Redactor;
use betterlite_router::deployment_catalog::scope::litellm_model;
use betterlite_router::deployment_credentials::selection::SelectedDeployment;
use betterlite_router::deployment_identity::spec::DeploymentSpec as Spec;
use betterlite_router::model_catalog_lookup::fields::text;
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
use crate::state::ServerState;

use super::cached::{Logged, Served, embedding_attempt};
use super::failed::{pre_call_failed, step_failure};
use super::vertex::{Settings, startup_settings};
use super::wildcard::{self, Source, WildcardError};
use super::{
    EmbeddingState, StepParts, execute, internal_message, parse_request, provider, render, routed,
};

type Resolved = Result<(ChatDeployment, Settings), WildcardError>;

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
        Ok(output) => Box::pin(routed_embedding(state, request, hooks, output)).await,
        Err(error) => Box::pin(pre_call_failed(state, error, &hooks.key, server)).await,
    }
}

fn decoded_input(server: &ServerState, data: &JsonMap) -> Option<JsonValue> {
    let tokens = Vec::<Vec<u32>>::deserialize(data.get("input")?).ok()?;
    let model = data.get("model")?.as_str()?;
    let catalog;
    let backend = if let Some(router) = server.shared.router.get() {
        catalog = router.catalog_snapshot();
        let indices = catalog.name_index.get(model)?;
        litellm_model(catalog.models.get(*indices.first()?)?)
    } else {
        let rows = &server.executor.deployments;
        let row = rows.iter().find(|row| row.model_group == model)?;
        row.litellm_model.as_str()
    };
    let prefixes = ["openai", "azure", "hosted_vllm", "nebius"];
    if backend == "text-embedding-ada-002"
        || prefixes.iter().any(|prefix| backend.starts_with(prefix))
    {
        return None;
    }
    let runtime = server.anthropic_runtime.runtime.as_deref().ok()?;
    let texts = tokens
        .iter()
        .map(|ids| runtime.engine.decode(ids).map(JsonValue::String));
    texts.collect::<Result<_, _>>().ok().map(JsonValue::Array)
}

fn parse_hooked_embedding(
    original: &JsonMap,
    hooked: &JsonMap,
    call_id: &str,
    redactor: &Redactor,
) -> Result<EmbeddingRequest, Box<Response>> {
    let fields = provider_body(original, hooked, ["mock_delay", "mock_timeout"]);
    let encoded = serde_json::to_vec(&fields).map_err(|error| {
        Box::new(internal_message(
            &error.to_string(),
            call_id,
            None,
            redactor,
        ))
    })?;
    parse_request(&encoded)
        .map_err(|error| Box::new(render(route_error(&error, redactor), call_id, None, None)))
}

async fn routed_embedding(
    state: &EmbeddingState,
    request: StepRequest<'_>,
    hooks: RouteHooks,
    output: PreCallOutput,
) -> Response {
    let (call_id, hooked) = hooks.attach(output);
    let redactor = &state.executor.redactor;
    let logging = Some(&hooked.logging);
    let exit = match SuccessExit::for_step(&request.server, logging, false).await {
        Ok(exit) => exit,
        Err(error) => return internal_message(&error.to_string(), &call_id, None, redactor),
    };
    let failure = match step_failure(state, &request.server).await {
        Ok(failure) => failure,
        Err(error) => return internal_message(&error.to_string(), &call_id, None, redactor),
    };
    let config = &request.server.config.sections.error_body_call_id;
    let call = RouteCall {
        id: &call_id,
        started: request.started,
        include_call_id: config.include_call_id_in_error_body,
        stepped: Some(hooked),
        exit,
    };
    if request.server.shared.router.get().is_some() {
        return Box::pin(routed::embedding(state, &request, call, failure)).await;
    }
    direct(state, &request, call, failure).await
}

async fn direct(
    state: &EmbeddingState,
    request: &StepRequest<'_>,
    call: RouteCall<'_>,
    failure: StepFailure,
) -> Response {
    let call_id = call.id;
    let redactor = &state.executor.redactor;
    let Some(hooked) = &call.stepped else {
        return internal_message("embedding hooks missing", call_id, None, redactor);
    };
    let parsed = match parse_hooked_embedding(&request.data, &hooked.data, call_id, redactor) {
        Ok(parsed) => parsed,
        Err(reply) => return *reply,
    };
    let model = hooked.data.get("model").and_then(JsonValue::as_str);
    let row = match provider::direct(state, model, call_id).await {
        Ok(row) => row,
        Err(answer) => return *answer,
    };
    let mut bound = state.clone();
    let settings = startup_settings(&request.server, row);
    let route = match provider::bind(&mut bound, &request.server, row, settings, &hooked.data) {
        Ok(task) => (row.clone(), task),
        Err(error) => return internal_message(&error.to_string(), call_id, None, redactor),
    };
    let attempt = embedding_attempt(state, &request.server, &route, &hooked.data).await;
    let (deployment, _) = &route;
    let parts = StepParts {
        attempt,
        failure: Some(failure),
    };
    execute(&bound, parsed, deployment, call, parts).await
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
    let body = match serde_json::to_value(WireResponse::from(&result.response)) {
        Ok(body) => body,
        Err(error) => return internal_message(&error.to_string(), call.id, None, redactor),
    };
    finish(body, headers, served.logged, call, redactor).await
}

pub(super) async fn finish(
    body: JsonValue,
    mut headers: HeaderMap,
    logged: Logged,
    call: RouteCall<'_>,
    redactor: &Redactor,
) -> Response {
    let (Some(mut step), Some(exit)) = (call.stepped, call.exit) else {
        return (headers, Json(body)).into_response();
    };
    let hit = matches!(logged, Logged::CacheHit);
    let reply = match logged.reply(&body, step.answered_at) {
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

// get_llm_provider qualifies the expansion for the adapter while LiteLLM still names it as expanded, so each registration resolves alone
pub(super) fn expanded(server: &ServerState, row: &Spec, source: &Source) -> Resolved {
    let Source::Pattern(pairs) = source else {
        return wildcard::resolved(server, row, source);
    };
    for pair in pairs {
        let declared = text(&pair.deployment.litellm_params, "custom_llm_provider");
        let provider = declared.filter(|name| !name.is_empty());
        // LiteLLM answers 400 for a bare provider name, so that registration never resolves
        if provider.is_some_and(|name| pair.model == name) {
            continue;
        }
        let model = match provider {
            Some(name)
                if pair
                    .model
                    .split_once('/')
                    .is_none_or(|(head, _)| head != name) =>
            {
                format!("{name}/{}", pair.model)
            }
            Some(_) | None => pair.model.clone(),
        };
        let deployment = pair.deployment.clone();
        let alone = Source::Pattern(vec![SelectedDeployment { deployment, model }]);
        match wildcard::resolved(server, row, &alone) {
            Err(WildcardError::Unregistered) => {}
            Ok((mut resolved, settings)) => {
                pair.model.clone_into(&mut resolved.litellm_model);
                return Ok((resolved, settings));
            }
            Err(error) => return Err(error),
        }
    }
    Err(WildcardError::Unregistered)
}
