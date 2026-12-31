use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use axum::Json as AxumJson;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse as _, Response};
use betterlite_config::sections::settings::JsonValue;
use betterlite_context::call_context::{CallContext, CallInputs};
use betterlite_core::api::media_relay_logging::spend::decimal_json;
use betterlite_core::cost::prepare::{ResponseView, TypedResponse};
use betterlite_core::cost::usage::{BillingUsage, ResponseKind};
use betterlite_core::dispatch::error::DispatchError;
use betterlite_core::operation::image_generation::ImageRouteFailure;
use betterlite_core::operation::{CallResult, Entry, Operation};
use betterlite_core::routes::CallType;
use betterlite_models::call_helpers::headers::AdditionalHeaders;
use betterlite_models::decisions::Json;
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_openai::edenai_common::{RESPONSE_COST_HEADER, cost_value};
use betterlite_openai::openai_base_config::Object as JsonMap;
use indexmap::IndexMap;
use tokio_util::task::TaskTracker;
use uuid::Uuid;

use crate::api::response_tail::header_input;
use crate::cost_service::deployment::{CUSTOM_LLM_PROVIDER, CostInputs, calculate, cost_request};
use crate::custom_headers::{custom_headers, input::KeyHeaderView};
use crate::routing::simple_shuffle::pick_deployment;
use crate::state::ServerState;

use super::{ImageState, Incoming, error};

// B8399 owns the proxy's hook and status services; the route keeps their four effects behind this port
#[async_trait]
pub(crate) trait ImageHooks: Send + Sync {
    fn success_status(&self, _call_id: &str, tasks: Option<&TaskTracker>) {
        if let Some(tracker) = tasks {
            tracker.spawn(async {});
        }
    }
    async fn post_success(&self, _data: &JsonMap, body: Json) -> Result<Json, ImageRouteFailure> {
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

pub(super) struct Answer<'call> {
    pub(super) incoming: &'call Incoming,
    pub(super) deployment: &'call ChatDeployment,
    pub(super) data: JsonMap,
    pub(super) call_id: &'call str,
    pub(super) entry: &'static str,
}

pub(super) async fn execute(
    state: &ImageState,
    operation: Operation,
    answer: &Answer<'_>,
) -> Response {
    let result = dispatch(state, operation, answer).await.map(|mut body| {
        let cost = generation_cost(&mut body);
        (body, cost)
    });
    // image_generation gives get_custom_headers only the cost, never the provider's additional headers.
    let headers = AdditionalHeaders::new();
    respond(state, answer, result, &headers, CallType::AimageGeneration).await
}

pub(super) async fn dispatch(
    state: &ImageState,
    mut operation: Operation,
    answer: &Answer<'_>,
) -> Result<Json, DispatchError> {
    let context = CallContext::start(CallInputs {
        now: SystemTime::now,
        id: Uuid::new_v4,
        deadline: None,
        privacy: false,
    });
    if answer.deployment.litellm_model.starts_with("openrouter/") {
        if let Operation::ImageGeneration(call) = &mut operation {
            answer.apply_defaults(&mut call.optional_params);
        } else if let Operation::ImageEdit(call) = &mut operation {
            answer.apply_defaults(&mut call.options);
        }
    }
    let entry = operation.entry();
    let result = state.dispatch.execute(operation, &context).await?;
    match (entry, result) {
        (Entry::ImageGeneration, CallResult::ImageGeneration(generated)) => Ok(generated.body),
        (Entry::ImageEdit, CallResult::ImageEdit(mut edited)) => {
            // OpenAI-compatible replies can carry arbitrary fields. Only the edit port can supply headers.
            if let Json::Object(body) = &mut edited.body {
                body.shift_remove("_hidden_params");
            }
            Ok(edited.body)
        }
        _other => Err(DispatchError::NotBuilt {
            entry: answer.entry,
        }),
    }
}

pub(super) async fn respond(
    state: &ImageState,
    answer: &Answer<'_>,
    executed: Result<(Json, Option<JsonValue>), DispatchError>,
    headers: &AdditionalHeaders,
    call_type: CallType,
) -> Response {
    let (reply, mut cost) = match executed {
        Ok(outputs) => outputs,
        Err(source) => {
            let failure = error::dispatch_failure(&source);
            return failure_response(state, &answer.data, &failure, answer.call_id).await;
        }
    };
    if cost.is_none() && answer.deployment.litellm_model.starts_with("openrouter/") {
        cost = deployment_cost(answer, &reply, call_type).await;
    }
    let hooks = state.hooks.as_ref();
    hooks.success_status(answer.call_id, Some(&answer.incoming.tasks));
    let final_body = match hooks.post_success(&answer.data, reply).await {
        Ok(body) => body,
        Err(failure) => {
            return failure_response(state, &answer.data, &failure, answer.call_id).await;
        }
    };
    let mut response_headers = match route_headers(state, answer, cost, headers) {
        Ok(values) => values,
        Err(source) => {
            let failure = error::provider_failure(500, source.to_string());
            return failure_response(state, &answer.data, &failure, answer.call_id).await;
        }
    };
    response_headers.extend(hooks.response_headers(&answer.data, &final_body).await);
    (StatusCode::OK, response_headers, AxumJson(final_body)).into_response()
}

pub(super) async fn deployment_or_failure<'state>(
    state: &'state ImageState,
    data: &JsonMap,
    call_id: &str,
) -> Result<&'state ChatDeployment, Box<Response>> {
    let Some(model) = data.get("model").and_then(JsonValue::as_str) else {
        let failure = error::missing_model();
        return Err(Box::new(
            failure_response(state, data, &failure, call_id).await,
        ));
    };
    let selected = pick_deployment(&state.calls.executor, model)
        .map_err(|_reason| error::unknown_model(model));
    match selected {
        Ok(deployment) => Ok(deployment),
        Err(failure) => Err(Box::new(
            failure_response(state, data, &failure, call_id).await,
        )),
    }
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

// Key auth installs the same server and live deployment prices used for other inference routes.
async fn deployment_cost(
    answer: &Answer<'_>,
    reply: &Json,
    call_type: CallType,
) -> Option<JsonValue> {
    let server = answer.incoming.parts.extensions.get::<Arc<ServerState>>()?;
    let deployment = answer.deployment;
    let slot = server
        .executor
        .deployments
        .iter()
        .position(|row| row.model_id == deployment.model_id)?;
    let hidden = IndexMap::from([(
        CUSTOM_LLM_PROVIDER.to_owned(),
        Json::Text(String::from("openrouter")),
    )]);
    let view = ResponseView::Typed(TypedResponse {
        kind: ResponseKind::Image,
        model: None,
        usage: BillingUsage::Absent,
        service_tier: None,
        hidden_params: Some(&hidden),
    });
    // Billing takes prices from the selected deployment, never from request metadata.
    let mut params = IndexMap::new();
    for field in ["size", "quality"] {
        if let Some(value) = answer.data.get(field).and_then(JsonValue::as_str) {
            params.insert(field.to_owned(), Json::Text(value.to_owned()));
        }
    }
    // Borrow the response for billing so inline images stay in the single body owned by the route.
    let inputs = CostInputs::new(params, Json::Null, view);
    let empty = IndexMap::new();
    let mut bill = cost_request(deployment, &hidden, &inputs, &empty, call_type);
    bill.body = Some(reply);
    let price = calculate(server, slot, bill).await?;
    reported_cost(decimal_json(price.amount))
}

// Generation still carries its metadata in the body. Remove it before the hooks and public reply.
fn generation_cost(reply: &mut Json) -> Option<JsonValue> {
    if let Json::Object(body) = reply
        && let Some(Json::Object(mut hidden)) = body.shift_remove("_hidden_params")
        && let Some(Json::Object(mut headers)) = hidden.shift_remove("additional_headers")
    {
        return headers
            .shift_remove(RESPONSE_COST_HEADER)
            .and_then(reported_cost);
    }
    None
}

pub(super) fn reported_cost(value: Json) -> Option<JsonValue> {
    match value {
        Json::Number(cost) => Some(JsonValue::Number(cost)),
        Json::Text(text) => {
            let cost = cost_value(&JsonValue::String(text))?.normalize();
            // LiteLLM converts the gateway cost to a float but preserves the provider header verbatim.
            let number = if cost.is_integer() {
                format!("{cost}.0")
            } else {
                cost.to_string()
            };
            number.parse().ok().map(JsonValue::Number)
        }
        Json::Null | Json::Bool(_) | Json::List(_) | Json::Object(_) => None,
    }
}

// image_endpoints calls get_custom_headers with the deployment's identity as the response's hidden params
fn route_headers(
    state: &ImageState,
    answer: &Answer<'_>,
    cost: Option<JsonValue>,
    provider: &AdditionalHeaders,
) -> Result<HeaderMap, serde_json::Error> {
    let mut hidden = JsonMap::new();
    hidden.insert(
        String::from("model_id"),
        JsonValue::String(answer.deployment.model_id.clone()),
    );
    hidden.insert(
        String::from("api_base"),
        JsonValue::String(answer.deployment.api_base.clone()),
    );
    hidden.insert(
        String::from("additional_headers"),
        serde_json::to_value(provider)?,
    );
    let key = KeyHeaderView::from_key(&answer.incoming.auth).unwrap_or_default();
    let mut input = header_input(key, Some(answer.call_id), &hidden, &answer.data, cost);
    input.version = Some(env!("CARGO_PKG_VERSION").to_owned());
    Ok(custom_headers(&input, state.detailed_timing))
}

// the trusted call id, model, prompt and messages are route fields; everything else reaches the SDK as optional params
pub(super) fn optional_fields(data: &JsonMap) -> IndexMap<String, Json> {
    let mut optional = IndexMap::new();
    for (name, value) in data {
        if !matches!(
            name.as_str(),
            "model" | "prompt" | "messages" | "litellm_call_id"
        ) {
            optional.insert(
                name.clone(),
                serde_json::from_value(value.clone()).unwrap_or(Json::Null),
            );
        }
    }
    optional
}

pub(super) fn now_seconds() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| i64::try_from(elapsed.as_secs()).unwrap_or(i64::MAX))
        .unwrap_or_default()
}
