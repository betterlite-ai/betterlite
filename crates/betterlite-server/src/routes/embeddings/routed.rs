use std::mem;
use std::sync::{Arc, Mutex, PoisonError};

use super::wildcard::{self, Source};
use crate::state::ServerState;
use axum::http::HeaderMap;
use axum::response::Response;
use betterlite_auth::resolved_key::auth::{UserAPIKeyAuth, readers::team_id};
use betterlite_auth::vector_index_admin::auth_is_proxy_admin;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::operation::embedding::{self, EmbeddingRoute};
use betterlite_error::proxy_model_not_found::ProxyModelNotFoundError;
use betterlite_models::decisions::Json;
use betterlite_models::deployment_filters::OrderedDeployment;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_router::deployment_catalog::types::{Authority, LookupRequest};
use betterlite_router::deployment_credentials::selection::SelectedDeployment;
use betterlite_router::deployment_credentials::selection::deployment_usable_by_team;
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use betterlite_router_ports::router_caches::reads::CooldownReads;
use betterlite_sdk::call_setup::RequestMap;
use chrono::Utc;
use opentelemetry::{Context, context::FutureExt as _};
use serde_json::Number;

use super::cached::Logged;
use super::failed::StepFailure;
use super::render;
use super::stepped::{StepRequest, finish};
use super::{EmbeddingState, internal_message};
use crate::api::response_tail::header_cost;
use crate::app::inference::json_tail::{TailCall, success_headers};
use crate::app::inference::router_calls::text_executors::EMBEDDING;
use crate::app::inference::router_routing::single::{self, Intake};
use crate::messages_call::{MessagesCallError, outcome::MessagesOutcome};
use crate::routes::chat::call_hooks::failure::{RaisedAt, exception_response, hook_exception};
use crate::routes::chat::call_hooks::{CallFailure, Hooked, RouteCall};
use crate::routes::chat::provider_fields::provider_body;

// Cache hits, partial hits and Foundry's projected headers are local to the HTTP response.
pub(super) struct EmbeddingStep {
    pub(super) state: EmbeddingState,
    pub(super) data: JsonMap,
    pub(super) result: Arc<Mutex<Receipt>>,
}

#[derive(Default)]
pub(super) struct Receipt {
    pub(super) served: Option<(Logged, Option<HeaderMap>)>,
    pub(super) failure: Option<(String, EmbeddingRoute)>,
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
    let (result, outcome) = invoke(state, request, &mut step, id).await;
    match outcome {
        Ok(MessagesOutcome::Message { body, hidden }) => {
            call.stepped = Some(step);
            reply(request, call, (body, hidden), result).await
        }
        Ok(MessagesOutcome::Stream { .. }) => {
            internal_message("unexpected embedding stream", id, None, redactor)
        }
        Err(CallFailure::Hook(error)) => {
            let raised = hook_exception(error, RaisedAt::Handler);
            exception_response(&raised, Some(id), call.include_call_id)
        }
        Err(CallFailure::Call(mut error)) => {
            if let MessagesCallError::NotFound(missing) = error {
                return not_found(state, missing, id);
            }
            cooldown(&request.server, &step, &mut error).await;
            let model_id = restore_provider_error(&mut error, result.failure);
            Box::pin(failure.routed(error, step, id, model_id.as_deref())).await
        }
    }
}

async fn invoke(
    state: &EmbeddingState,
    request: &StepRequest<'_>,
    step: &mut Hooked,
    id: &str,
) -> (
    Receipt,
    Result<MessagesOutcome, CallFailure<MessagesCallError>>,
) {
    let fields = provider_body(&request.data, &step.data, ["mock_delay", "mock_timeout"]);
    let server = &request.server;
    let receipt = Arc::new(Mutex::new(Receipt::default()));
    let context = Context::current_with_value(EmbeddingStep {
        state: state.clone(),
        data: step.data.clone(),
        result: Arc::clone(&receipt),
    });
    let intake = Intake {
        fields,
        logging: Arc::clone(&step.logging),
        id: id.to_owned(),
    };
    let future = single::invoke(server, EMBEDDING, step, intake, state.read_through.clone());
    let outcome = Box::pin(future.with_context(context)).await;
    step.answered_at = Utc::now().fixed_offset();
    let result = mem::take(&mut *receipt.lock().unwrap_or_else(PoisonError::into_inner));
    (result, outcome)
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

async fn reply(
    request: &StepRequest<'_>,
    call: RouteCall<'_>,
    (mut body, hidden): (JsonMap, JsonMap),
    result: Receipt,
) -> Response {
    let server = &request.server;
    let redactor = &server.executor.redactor;
    let id = call.id;
    let Some(step) = &call.stepped else {
        return internal_message("embedding hooks missing", id, None, redactor);
    };
    if let Some(JsonValue::String(model)) = request.data.get("model") {
        body.insert("model".to_owned(), JsonValue::String(model.clone()));
    }
    let tail = TailCall {
        state: server,
        key: &step.hooks.key,
        request: request.parts,
        call_id: Some(id),
        version: env!("CARGO_PKG_VERSION"),
    };
    let cost = header_cost(&hidden, &step.data);
    let mut headers = match success_headers(&tail, &step.data, &hidden, cost) {
        Ok(headers) => headers,
        Err(error) => return internal_message(&error.to_string(), id, None, redactor),
    };
    let (logged, projected) = result.served.unwrap_or((Logged::Answer, None));
    headers.extend(projected.unwrap_or_default());
    let value = JsonValue::Object(body);
    Box::pin(finish(value, headers, logged, call, redactor)).await
}

// The router retains the provider headers. The embedding operation also knows the
// upstream's custom error type and parameter, which the generic status class lacks.
fn restore_provider_error(
    error: &mut MessagesCallError,
    failure: Option<(String, EmbeddingRoute)>,
) -> Option<String> {
    let (id, route) = failure?;
    let MessagesCallError::Call(call) = error else {
        return None;
    };
    if call.cooldown.is_some() || call.status != Some(route.failure.status) {
        return None;
    }
    call.message = route.message;
    call.error_type = Some(route.failure.error_type);
    call.param = route.failure.param;
    Some(id)
}

// A named ID bypasses the router's pool screen. An inaccessible ID must not
// fall through to a public pattern, even when both match the requested name.
pub(crate) fn admit(
    state: &ServerState,
    caller: Option<&UserAPIKeyAuth>,
    model: &str,
    args: &mut RequestMap,
) -> Result<(), MessagesCallError> {
    let Some(router) = state.shared.router.get() else {
        return Ok(());
    };
    let snapshot = router.catalog_snapshot();
    let authority = Authority {
        team_id: caller.and_then(team_id),
        proxy_admin: caller.is_some_and(auth_is_proxy_admin),
    };
    let missing =
        || MessagesCallError::NotFound(ProxyModelNotFoundError::new("/embeddings", model, true));
    if snapshot.model_names.contains(model) {
        return Ok(());
    }
    if let Some(row) = snapshot
        .id_index
        .get(model)
        .and_then(|index| snapshot.models.get(*index))
    {
        return (authority.proxy_admin || deployment_usable_by_team(row, authority.team_id))
            .then_some(())
            .ok_or_else(missing);
    }
    // Only adapters that understand an expanded embedding model may compete.
    // Leave selection and the relative weights of all supported rows to the router.
    let lookup = LookupRequest {
        model,
        authority,
        specific_deployment: false,
    };
    let indexes = router.indexes_snapshot();
    let catalog = (&*router, &*snapshot, &*indexes);
    let Ok((found, Source::Pattern(pairs))) = wildcard::candidates(catalog, &lookup, state) else {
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
    let detail = state
        .executor
        .redactor
        .redact_internal_details(&missing.detail.error);
    let mut route = embedding::EmbeddingRoute::internal(detail.clone());
    route.failure.status = ProxyModelNotFoundError::STATUS.as_u16();
    "invalid_request_error".clone_into(&mut route.failure.error_type);
    render(route, id, None, Some(detail))
}
