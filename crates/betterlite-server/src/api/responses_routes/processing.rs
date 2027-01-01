use std::sync::{Arc, PoisonError};

use super::answer::{AnswerRequest, CalledRequest, answer};
use super::handler::{CreateCaller, CreateState, execute};
use crate::api::anthropic_messages_routes::errors::answer::sse_wrap_failure;
use crate::api::response_tail::{header_cost, header_input, header_view, logging_view};
use crate::api::responses_read_routes::error::internal;
use crate::cost_service::deployment::{CUSTOM_LLM_PROVIDER, CostInputs, calculate, cost_request};
use crate::custom_headers::input::{CustomHeadersError, CustomHeadersInput, KeyHeaderView};
use crate::first_byte_sse::{ProducedResponse, open_sse_before_first_byte};
use crate::keepalive_interval::{DeploymentLookup, PingSetting, ttft_interval_for};
use crate::management_effects::wrapper::default_management_auth;
use crate::state::ServerState;
use crate::{pre_call::step_port::PreCallOutput, sse_error_frames::SseFailure};
use axum::{http::HeaderValue, response::Response};
use betterlite_auth::resolved_key::auth::{AuthError, UserAPIKeyAuth};
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::media_relay_logging::spend::decimal_json;
use betterlite_core::api::response_id_traversal::response_id::{ResponseRewriteError, transcode};
use betterlite_core::api::responses_input_content::is_truthy;
use betterlite_core::cost::prepare::{ResponseView, TypedResponse};
use betterlite_core::cost::usage::provider_cost::hidden_response_cost;
use betterlite_core::cost::usage::{BillingUsage, ResponseKind};
use betterlite_core::operation::responses::ResponsesResult;
use betterlite_core::routes::CallType;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::api::responses_objects::ResponsesApiResponse;
use betterlite_openai::edenai_common::set_response_cost;
use betterlite_openai::{chat::deployment::ChatDeployment, openai_base_config::Object};
use opentelemetry::context::FutureExt as _;

pub(super) async fn respond(
    state: Arc<CreateState>,
    prepared: PreCallOutput,
    caller: CreateCaller,
) -> Response {
    let interval = keepalive(&state, &prepared);
    let call_id = prepared.logging.litellm_call_id.clone();
    let compaction = caller.compaction.clone();
    let produced = async move {
        let routed = execute(&state, prepared, caller).with_context(compaction);
        Ok::<ProducedResponse, SseFailure>(Box::pin(routed).await)
    };
    let mut response =
        open_sse_before_first_byte(Box::pin(produced), interval, "text/event-stream", None)
            .await
            .unwrap_or_else(|error| sse_wrap_failure(&error));
    if let Ok(value) = HeaderValue::from_str(&call_id) {
        response.headers_mut().insert("x-litellm-call-id", value);
    }
    response
}

fn keepalive(state: &CreateState, prepared: &PreCallOutput) -> Option<PingSetting> {
    let view = state.server.shared.router_views.current();
    let settings = &state.server.config.sections.assistant_keepalive;
    let lookup = view
        .as_ref()
        .map(|router| -> &dyn DeploymentLookup { router });
    ttft_interval_for(
        lookup,
        &JsonValue::Object(prepared.data.clone()),
        // ast-grep-ignore: no-long-names - the shared config field retains its wire name
        settings.sse_keepalive_ping_interval_seconds.as_ref(),
    )
    .map(|duration| PingSetting::Seconds(duration.as_secs_f64()))
}

#[derive(Debug, thiserror::Error)]
pub(super) enum HeaderError {
    #[error(transparent)]
    Auth(#[from] AuthError),
    #[error(transparent)]
    Key(#[from] CustomHeadersError),
    #[error(transparent)]
    Logging(#[from] ResponseRewriteError),
}

pub(super) fn headers(
    version: &str,
    prepared: &PreCallOutput,
    source_key: Option<&UserAPIKeyAuth>,
) -> Result<CustomHeadersInput, HeaderError> {
    let auth = default_management_auth(source_key)?;
    let (logging, request_data) = logging_view(prepared)?;
    let key = KeyHeaderView::from_key(&auth)?;
    let call_id = &prepared.logging.litellm_call_id;
    let empty = Object::new();
    let mut input = header_input(key, Some(call_id), &empty, &empty, None);
    input.request_data = request_data;
    input.version = Some(version.to_owned());
    input.logging = Some(logging);
    Ok(input)
}

// Price the native response before the route replaces its model with the client's alias.
pub(crate) async fn priced(
    server: &ServerState,
    mut created: ResponsesResult,
    index: Option<usize>,
    data: &Object,
) -> ResponsesResult {
    let ResponsesResult::Responses(stamped) = &mut created else {
        return created;
    };
    let hidden = &mut stamped.hidden;
    // Native creation stamps a fresh provider map. Eden AI's reported cost survives on usage.
    if text(hidden.get(CUSTOM_LLM_PROVIDER)) == Some("edenai") {
        let reported = stamped.response.usage.as_ref().and_then(|usage| usage.cost);
        set_response_cost(hidden, reported);
    }
    if !matches!(hidden.get("response_cost"), None | Some(Json::Null)) {
        return created;
    }
    if let Ok(Some(cost)) = hidden_response_cost(Some(hidden)) {
        hidden.insert("response_cost".to_owned(), decimal_json(cost));
        return created;
    }
    if let Some(slot) = index
        && let Some(deployment) = server.executor.deployments.get(slot)
        && let Ok(inputs) = cost_inputs(data, &stamped.response, hidden, deployment)
    {
        let empty = JsonObject::new();
        let request = cost_request(deployment, hidden, &inputs, &empty, CallType::Aresponses);
        if let Some(cost) = calculate(server, slot, request).await {
            hidden.insert("response_cost".to_owned(), decimal_json(cost.amount));
        }
    }
    created
}

fn cost_inputs<'reply>(
    data: &Object,
    response: &'reply ResponsesApiResponse,
    hidden: &'reply JsonObject,
    deployment: &ChatDeployment,
) -> Result<CostInputs<'reply>, ResponseRewriteError> {
    let mut params: JsonObject = transcode(data)?;
    let configured = &deployment.request_params;
    let service_tier = configured.service_tier.clone().map(Json::Text);
    for (name, value) in [
        ("service_tier", service_tier),
        ("tools", configured.tools.clone()),
        ("web_search_options", configured.web_search_options.clone()),
    ] {
        if let Some(default) = value
            && matches!(params.get(name), None | Some(Json::Null))
        {
            params.insert(name.to_owned(), default);
        }
    }
    let usage = response.usage.as_ref();
    let view = ResponseView::Typed(TypedResponse {
        kind: ResponseKind::Responses,
        model: response.model.as_deref(),
        usage: usage.map_or(BillingUsage::Absent, BillingUsage::Response),
        service_tier: text(response.extra.get("service_tier")),
        hidden_params: Some(hidden),
    });
    Ok(CostInputs::new(params, transcode(response)?, view))
}

pub(super) const fn text(value: Option<&Json>) -> Option<&str> {
    match value {
        Some(Json::Text(name)) => Some(name.as_str()),
        _ => None,
    }
}

pub(super) async fn answered(
    state: &CreateState,
    created: ResponsesResult,
    headers: &mut CustomHeadersInput,
    request: &AnswerRequest<'_>,
    called: &mut CalledRequest,
) -> ProducedResponse {
    let hidden = &headers.hidden_params;
    let field = |key: &str| hidden.get(key)?.as_str().map(str::to_owned);
    headers.model_id = field("model_id");
    headers.api_base = field("api_base");
    headers.timeout = hidden.get("timeout").and_then(JsonValue::as_f64);
    if let Some(JsonValue::Object(extra)) = hidden.get("additional_headers") {
        headers.extra.extend(extra.clone());
    }
    headers.response_cost =
        header_cost(hidden, &called.hooked.data).filter(|cost| is_truthy(Some(cost)));
    let log_state = &called.log.state;
    let view = header_view(&log_state.lock().unwrap_or_else(PoisonError::into_inner));
    match view {
        Ok(logging) => headers.logging = Some(logging),
        Err(error) => return ProducedResponse::Plain(internal(&error.to_string())),
    }
    answer(state, created, request, &headers.hidden_params, called).await
}
