use std::sync::{Arc, Mutex, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use axum::Json as AxumJson;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse as _, Response};
use betterlite_auth::vector_index_admin::auth_is_proxy_admin;
use betterlite_config::sections::settings::JsonValue;
use betterlite_context::call_context::{CallContext, CallInputs};
use betterlite_core::api::media_relay_logging::spend::decimal_json;
use betterlite_core::api::response_id_traversal::response_id::ResponseRewriteError;
use betterlite_core::cost::prepare::{ResponseView, TypedResponse};
use betterlite_core::cost::usage::{BillingUsage, ResponseKind};
use betterlite_core::dispatch::Dispatch;
use betterlite_core::dispatch::error::DispatchError;
use betterlite_core::operation::image_generation::ImageRouteFailure;
use betterlite_core::operation::{CallResult, Entry, Operation};
use betterlite_core::routes::CallType;
use betterlite_logging::logging_failure::FailureClock as _;
use betterlite_logging::logging_state::LoggingState;
use betterlite_models::decisions::Json;
use betterlite_openai::api::image_contracts::records::ImageParams;
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_openai::edenai_common::cost_value;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_openai::openrouter_image::shared::ImageHiddenParams;
use chrono::{DateTime, FixedOffset};
use indexmap::IndexMap;
use serde::Serialize;
use tokio_util::task::TaskTracker;
use uuid::Uuid;

use super::edit::Uploads;
use super::provider::{EDIT, GENERATE, ImageProvider, RAW_PROMPT};
use crate::api::llm_api_exception::convert::RouteCallError;
use crate::api::response_tail::{header_cost, header_input, header_view};
use crate::api::vector_file_routes::failure::detail_response;
use crate::app::inference::google_sdk_call::converted;
use crate::app::inference::router_calls::router_calls;
use crate::app::inference::router_routing::failure::class_failure;
use crate::app::inference::router_routing::images::steps;
use crate::app::inference::success_logging::SuccessExit;
use crate::cost_service::deployment::{CUSTOM_LLM_PROVIDER, CostInputs, calculate, cost_request};
use crate::custom_headers::{custom_headers, input::KeyHeaderView};
use crate::messages_call::outcome::MessagesOutcome::{Message, Stream};
use crate::state::ServerState;

use self::edit_log::post_success;
use super::{ImageState, Incoming, error};

mod edit_log;

// B8399 owns the proxy's hook and status services; the route keeps their four effects behind this port
#[async_trait]
pub(crate) trait ImageHooks: Send + Sync {
    fn success_status(&self, _call_id: &str, tasks: Option<&TaskTracker>) {
        if let Some(tracker) = tasks {
            tracker.spawn(async {});
        }
    }
    async fn post_success(
        &self,
        _data: &JsonMap,
        body: Json,
        _logging: Option<&Logging>,
    ) -> Result<Json, ImageRouteFailure> {
        Ok(body)
    }
    #[cfg_attr(test, mutants::skip)]
    async fn response_headers(&self, _data: &JsonMap, _response: &Json) -> HeaderMap {
        HeaderMap::new()
    }
    async fn failure(&self, _data: &JsonMap, _failure: &ImageRouteFailure) {}
}

pub(crate) struct PassthroughHooks;

impl ImageHooks for PassthroughHooks {}

pub(crate) type Logging = Arc<Mutex<LoggingState>>;

pub(super) struct Answer<'call> {
    pub(super) incoming: &'call Incoming,
    pub(super) data: JsonMap,
    pub(super) logging: Option<Logging>,
    // an edit's success exit, settled before the call; generation builds its own logging object
    exit: Option<SuccessExit>,
    answered_at: DateTime<FixedOffset>,
}

#[derive(Debug, Default, Serialize)]
pub(super) struct ImageMetadata {
    #[serde(flatten)]
    pub(super) hidden: ImageHiddenParams,
    #[serde(skip_serializing_if = "IndexMap::is_empty")]
    pub(super) optional_params: ImageParams,
}

pub(super) async fn execute(
    state: &ImageState,
    mut data: JsonMap,
    incoming: &Incoming,
    edit: Option<(Uploads, Logging)>,
) -> Response {
    let Some(server) = incoming.parts.extensions.get::<Arc<ServerState>>() else {
        return detail_response(500, "missing server state for the image route");
    };
    let calls = match router_calls(server) {
        Ok(calls) => calls,
        Err(error) => return detail_response(500, &error.to_string()),
    };
    data.remove(RAW_PROMPT);
    let (guard, logging, route_type) = if let Some((uploads, logging)) = edit {
        let guard = calls.images.uploads.insert(&incoming.call_id, uploads);
        data.insert("file".to_owned(), JsonValue::String(guard.key.clone()));
        (Some(guard), Some(logging), EDIT)
    } else {
        (None, None, GENERATE)
    };
    // an edit never streams, so a post_call guardrail defers its success log
    let exit = match SuccessExit::for_step(server, logging.as_ref(), false).await {
        Ok(exit) => exit,
        Err(error) => return detail_response(500, &error.to_string()),
    };
    let pipeline = steps(state, server, &calls, &incoming.auth, route_type);
    let admin = auth_is_proxy_admin(&incoming.auth);
    let outcome = pipeline.call(data.clone(), admin, logging.as_ref()).await;
    let answered_at = calls.images.attempts.exit.runtime.clock.now();
    drop(guard);
    let answer = Answer {
        incoming,
        data,
        logging,
        exit,
        answered_at,
    };
    match outcome {
        Ok(Message { body, hidden }) => match complete(state, &answer, body, hidden).await {
            Ok(response) => response,
            Err(refusal) => error::exits::refused(state, server, &calls, answer, refusal).await,
        },
        Ok(Stream { .. }) => detail_response(500, "unexpected image stream"),
        Err(error) => {
            let failure = RouteCallError { route_type, error };
            Box::pin(error::failed(state, server, &calls, answer, failure)).await
        }
    }
}

pub(super) async fn dispatch_image(
    dispatch: &Dispatch,
    operation: Operation,
) -> Result<Json, DispatchError> {
    let context = CallContext::start(CallInputs {
        now: SystemTime::now,
        id: Uuid::new_v4,
        deadline: None,
        privacy: false,
    });
    let kind = operation.entry();
    let result = dispatch.execute(operation, &context).await?;
    let reply = match (kind, result) {
        (Entry::ImageGeneration, CallResult::ImageGeneration(generated)) => generated.body,
        (Entry::ImageEdit, CallResult::ImageEdit(edited)) => edited.body,
        _other => return Err(DispatchError::NotBuilt { entry: "image" }),
    };
    Ok(reply)
}

async fn complete(
    state: &ImageState,
    answer: &Answer<'_>,
    body: JsonMap,
    hidden: JsonMap,
) -> Result<Response, ImageRouteFailure> {
    let hooks = state.hooks.as_ref();
    let incoming = answer.incoming;
    hooks.success_status(&incoming.call_id, Some(&incoming.tasks));
    let reply = match converted(body) {
        Ok(content) => content,
        Err(error) => return Ok(detail_response(500, &class_failure(&error).to_string())),
    };
    let final_body = match post_success(hooks, answer, reply, &hidden).await {
        Ok(processed) => processed,
        Err(refusal) => return Err(refusal),
    };
    let mut response_headers = match route_headers(state, answer, &hidden) {
        Ok(values) => values,
        Err(error) => return Ok(detail_response(500, &error.to_string())),
    };
    response_headers.extend(hooks.response_headers(&answer.data, &final_body).await);
    Ok((StatusCode::OK, response_headers, AxumJson(final_body)).into_response())
}

pub(super) async fn failure_response(
    state: &ImageState,
    data: &JsonMap,
    failure: &ImageRouteFailure,
    call_id: &str,
) -> Response {
    state.hooks.failure(data, failure).await;
    error::render(failure, call_id, state.include_call_id)
}

pub(super) async fn deployment_cost(
    server: &ServerState,
    deployment: &ChatDeployment,
    reply: &Json,
    call_type: CallType,
    params: ImageParams,
) -> Option<Json> {
    let (provider, model) = deployment.litellm_model.split_once('/')?;
    let slot = ImageProvider::deployment_slot(server, deployment)?;
    let hidden = IndexMap::from([(
        CUSTOM_LLM_PROVIDER.to_owned(),
        Json::Text(provider.to_owned()),
    )]);
    let view = ResponseView::Typed(TypedResponse {
        kind: ResponseKind::Image,
        model: None,
        usage: BillingUsage::Absent,
        service_tier: None,
        hidden_params: Some(&hidden),
    });
    // Borrow the response for billing so inline images stay in the single body owned by the route.
    let inputs = CostInputs::new(params, Json::Null, view);
    let empty = IndexMap::new();
    let mut bill = cost_request(deployment, &hidden, &inputs, &empty, call_type);
    bill.body = Some(reply);
    let amount = match (provider, call_type) {
        ("openrouter", _) => calculate(server, slot, bill).await?.amount,
        ("gemini", CallType::AimageEdit) => {
            ImageProvider::studio_edit_cost(server, slot, model, &bill)?
        }
        _other => return None,
    };
    Some(decimal_json(amount))
}

pub(super) fn reported_cost(value: Json) -> Option<Json> {
    match value {
        Json::Number(cost) => Some(Json::Number(cost)),
        Json::Text(text) => {
            let cost = cost_value(&JsonValue::String(text))?.normalize();
            // LiteLLM converts the gateway cost to a float but preserves the provider header verbatim.
            let number = if cost.is_integer() {
                format!("{cost}.0")
            } else {
                cost.to_string()
            };
            number.parse().ok().map(Json::Number)
        }
        Json::Null | Json::Bool(_) | Json::List(_) | Json::Object(_) => None,
    }
}

fn route_headers(
    state: &ImageState,
    answer: &Answer<'_>,
    hidden: &JsonMap,
) -> Result<HeaderMap, ResponseRewriteError> {
    let key = KeyHeaderView::from_key(&answer.incoming.auth).unwrap_or_default();
    let call_id = hidden.get("litellm_call_id").and_then(JsonValue::as_str);
    let cost = hidden.get("response_cost").cloned();
    let mut input = header_input(key, call_id, hidden, &answer.data, cost);
    if let Some(logging) = &answer.logging {
        let state_guard = logging.lock().unwrap_or_else(PoisonError::into_inner);
        input.logging = Some(header_view(&state_guard)?);
        input.response_cost = header_cost(hidden, &answer.data);
    } else {
        // Generation passes only named arguments to get_custom_headers.
        input.extra.clear();
        input.fastest_batch = None;
        input.model_id = hidden
            .get("model_id")
            .and_then(JsonValue::as_str)
            .map(str::to_owned);
    }
    input.version = Some(env!("CARGO_PKG_VERSION").to_owned());
    Ok(custom_headers(&input, state.detailed_timing))
}

pub(super) fn now_seconds() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| i64::try_from(elapsed.as_secs()).unwrap_or(i64::MAX))
        .unwrap_or_default()
}
