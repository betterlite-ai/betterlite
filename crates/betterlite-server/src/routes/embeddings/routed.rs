use std::mem;
use std::sync::{Arc, Mutex, PoisonError};

use super::wildcard::{self, Source};
use super::{EmbeddingState, Ports, embeddings, internal_message, render, setup};
use crate::api::request_intake::IntakeCaller;
use crate::routes::completions::{completion_state, completions};
use crate::state::ServerState;
use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, request::Parts};
use axum::response::Response;
use betterlite_auth::resolved_key::auth::{UserAPIKeyAuth, readers::team_id};
use betterlite_auth::vector_index_admin::auth_is_proxy_admin;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::operation::embedding::{self, EmbeddingRoute};
use betterlite_error::proxy_model_not_found::ProxyModelNotFoundError;
use betterlite_models::decisions::Json;
use betterlite_models::deployment_filters::OrderedDeployment;
use betterlite_redact::secret::Redactor;
use betterlite_router::deployment_catalog::types::{Authority, LookupRequest};
use betterlite_router::deployment_credentials::selection::SelectedDeployment;
use betterlite_router::deployment_credentials::selection::deployment_usable_by_team;
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use betterlite_router_ports::router_caches::reads::CooldownReads;
use betterlite_sdk::call_setup::RequestMap;
use opentelemetry::{Context, context::FutureExt as _};
use serde_json::Number;

use super::cached::Logged;
use super::failed::StepFailure;
use super::stepped::{StepRequest, finish};
use super::vertex::Settings;
use crate::app::inference::router_calls::text_executors::EMBEDDING;
use crate::app::inference::router_routing::failure::generic_failure;
use crate::app::inference::router_routing::single::{self, ModelName};
use crate::messages_call::{MessagesCallError, outcome::MessagesOutcome};
use crate::routes::chat::call_hooks::failure::{RaisedAt, exception_response, hook_exception};
use crate::routes::chat::call_hooks::{CallFailure, Hooked, RouteCall};

// Cache hits, partial hits and Foundry's projected headers are local to the HTTP response.
pub(super) struct EmbeddingStep {
    pub(super) state: EmbeddingState,
    pub(super) result: Arc<Mutex<Receipt>>,
}

#[derive(Default)]
pub(super) struct Receipt {
    pub(super) served: Option<(Logged, Option<HeaderMap>)>,
    pub(super) failure: Option<(String, f64, EmbeddingRoute)>,
}

async fn invoke(
    state: &EmbeddingState,
    server: &Arc<ServerState>,
    step: &mut Hooked,
    id: &str,
) -> (
    Result<MessagesOutcome, CallFailure<MessagesCallError>>,
    Receipt,
) {
    let receipt = Arc::new(Mutex::new(Receipt::default()));
    let context = Context::current_with_value(EmbeddingStep {
        state: state.clone(),
        result: Arc::clone(&receipt),
    });
    let read = state.read_through.clone();
    let future = single::invoke(server, EMBEDDING, step, id, read);
    let outcome = Box::pin(future.with_context(context)).await;
    let result = mem::take(&mut *receipt.lock().unwrap_or_else(PoisonError::into_inner));
    (outcome, result)
}

pub(super) async fn embedding(
    state: &EmbeddingState,
    request: &StepRequest<'_>,
    mut call: RouteCall<'_>,
    failure: StepFailure,
) -> Response {
    let id = call.id;
    let redactor = &state.executor.redactor;
    let Some(mut step) = call.stepped.take() else {
        return internal_message("embedding hooks missing", id, None, redactor);
    };
    let (outcome, result) = invoke(state, &request.server, &mut step, id).await;
    match outcome {
        Ok(MessagesOutcome::Message { body, hidden }) => {
            let mut headers = match single::headers(&request.server, &step, id, &hidden) {
                Ok(headers) => headers,
                Err(error) => return internal_message(&error.to_string(), id, None, redactor),
            };
            call.stepped = Some(step);
            let (logged, projected) = result.served.unwrap_or((Logged::Answer, None));
            headers.extend(projected.unwrap_or_default());
            let model = ModelName(&hidden, &request.data);
            let reply = (JsonValue::Object(body), Some(model));
            Box::pin(finish(reply, headers, logged, call, redactor)).await
        }
        Ok(MessagesOutcome::Stream { .. }) => {
            internal_message("unexpected embedding stream", id, None, redactor)
        }
        Err(CallFailure::Hook(error)) => {
            let raised = hook_exception(error, RaisedAt::Handler);
            exception_response(&raised, Some(id), call.include_call_id)
        }
        Err(CallFailure::Call(mut error)) => {
            cooldown(&request.server, &step, &mut error).await;
            let model_id = restore_provider_error(&mut error, result.failure, redactor);
            Box::pin(failure.routed(error, step, id, model_id.as_deref())).await
        }
    }
}

async fn cooldown(server: &ServerState, step: &Hooked, error: &mut MessagesCallError) {
    if let MessagesCallError::Call(call) = error
        && (call.cooldown.is_some() || server.token_limits.is_none())
        && let Some(group) = step.data.get("model").and_then(JsonValue::as_str)
        && let Some(router) = server.shared.router.get()
    {
        let snapshot = router.catalog_snapshot();
        let indexes = router.indexes_snapshot();
        let catalog = (&*router, &*snapshot, &*indexes);
        let reads = server.token_limits.as_ref().map(|runtime| CooldownReads {
            service: Arc::clone(&runtime.cooldowns),
        });
        let limited =
            CooldownReads::exhausted(reads, catalog, group, &server.config.sections).await;
        call.cooldown = Some(limited.cooldown_time);
        call.status = Some(429);
        call.error_type = Some(limited.error_type.wire_name().to_owned());
        call.message = limited.message;
    }
}

// The generic status class lacks the upstream's custom error type and parameter.
fn restore_provider_error(
    error: &mut MessagesCallError,
    failure: Option<(String, f64, EmbeddingRoute)>,
    redactor: &Redactor,
) -> Option<String> {
    if let MessagesCallError::NotFound(missing) = error {
        missing.detail.error = redactor.redact_internal_details(&missing.detail.error);
    }
    let (id, timeout, route) = failure?;
    let MessagesCallError::Call(call) = error else {
        return None;
    };
    if call.cooldown.is_some() || call.status != Some(route.failure.status) {
        return None;
    }
    call.timeout = Some(timeout);
    call.message = route.message;
    call.error_type = Some(route.failure.error_type);
    call.param = route.failure.param;
    Some(id)
}

pub(super) fn lookup<'a>(model: &'a str, caller: Option<&'a UserAPIKeyAuth>) -> LookupRequest<'a> {
    let authority = Authority {
        team_id: caller.and_then(team_id),
        proxy_admin: caller.is_some_and(auth_is_proxy_admin),
    };
    LookupRequest {
        model,
        authority,
        specific_deployment: false,
    }
}

// An inaccessible deployment ID must never fall through to a public pattern.
pub(crate) fn admit(
    state: &ServerState,
    caller: Option<&UserAPIKeyAuth>,
    model: &str,
    args: &mut RequestMap,
) -> Result<(), MessagesCallError> {
    Settings::validate_overrides(args).map_err(generic_failure)?;
    let Some(router) = state.shared.router.get() else {
        return Ok(());
    };
    let snapshot = router.catalog_snapshot();
    let request = lookup(model, caller);
    let authority = request.authority;
    let missing =
        || MessagesCallError::NotFound(ProxyModelNotFoundError::new("/embeddings", model, true));
    if snapshot.model_names.contains(model) {
        return Ok(());
    }
    let named = snapshot.id_index.get(model);
    if let Some(row) = named.and_then(|index| snapshot.models.get(*index)) {
        return (authority.proxy_admin || deployment_usable_by_team(row, authority.team_id))
            .then_some(())
            .ok_or_else(missing);
    }
    // Only adapters that support the expanded embedding model may compete.
    let indexes = router.indexes_snapshot();
    let catalog = (&*router, &*snapshot, &*indexes);
    let Ok((found, Source::Pattern(pairs))) = wildcard::candidates(catalog, &request, state) else {
        return Ok(());
    };
    let eligible = found.candidates.deployments();
    if eligible.is_empty() {
        return Err(missing());
    }
    if eligible.len() != pairs.len() {
        restrict_patterns(args, eligible, &pairs);
    }
    Ok(())
}

fn restrict_patterns(
    args: &mut RequestMap,
    eligible: &[DeploymentSpec],
    pairs: &[SelectedDeployment],
) {
    let dropped = pairs
        .iter()
        .filter(|pair| !eligible.contains(&pair.deployment))
        .filter_map(|pair| pair.deployment.id())
        .map(|id| Json::Text(id.to_owned()))
        .collect();
    args.insert("_excluded_deployment_ids".to_owned(), Json::List(dropped));
    if let Some(order) = eligible.iter().filter_map(OrderedDeployment::order).min() {
        args.entry("_target_order".to_owned())
            .or_insert_with(|| Json::Number(Number::from(order)));
    }
}

pub(super) fn not_found(
    state: &EmbeddingState,
    missing: ProxyModelNotFoundError,
    id: &str,
) -> Response {
    let redactor = &state.executor.redactor;
    let detail = redactor.redact_internal_details(&missing.detail.error);
    let mut route = embedding::EmbeddingRoute::internal(detail.clone());
    route.failure.status = ProxyModelNotFoundError::STATUS.as_u16();
    "invalid_request_error".clone_into(&mut route.failure.error_type);
    render(route, id, None, Some(detail))
}

pub(crate) async fn alias(
    State((server, model, embedding)): State<(Arc<ServerState>, String, bool)>,
    caller: IntakeCaller,
    parts: Parts,
    body: Bytes,
) -> Response {
    let path = Some(Path(model));
    if embedding {
        let state = state_for_server(&server);
        return Box::pin(embeddings(State(state), path, caller, parts, body)).await;
    }
    let state = completion_state(&server);
    Box::pin(completions(State(state), path, caller, parts, body)).await
}

pub(super) fn state_for_server(server: &ServerState) -> EmbeddingState {
    let vertex = server.shared.cache_reinit.deps.vertex.clone();
    let read = server.model_read_through.read_through.clone();
    let executor = Arc::clone(&server.executor);
    setup(executor, Ports(vertex, read), server.embedding_runtimes())
}
