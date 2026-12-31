use std::time::{SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use axum::Json as AxumJson;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse as _, Response};
use betterlite_config::sections::settings::JsonValue;
use betterlite_context::call_context::{CallContext, CallInputs};
use betterlite_core::dispatch::error::DispatchError;
use betterlite_core::operation::image_generation::ImageRouteFailure;
use betterlite_core::operation::{CallResult, Operation};
use betterlite_models::decisions::Json;
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_openai::edenai_common::RESPONSE_COST_HEADER;
use betterlite_openai::openai_base_config::Object as JsonMap;
use indexmap::IndexMap;
use tokio_util::task::TaskTracker;
use uuid::Uuid;

use crate::api::response_tail::header_input;
use crate::custom_headers::{custom_headers, input::KeyHeaderView};
use crate::routing::simple_shuffle::pick_deployment;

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
    let context = CallContext::start(CallInputs {
        now: SystemTime::now,
        id: Uuid::new_v4,
        deadline: None,
        privacy: false,
    });
    let executed = match state.dispatch.execute(operation, &context).await {
        Ok(CallResult::ImageGeneration(mut generated)) => {
            let headers = provider_headers(&mut generated.body);
            // image_generation hands get_custom_headers no additional_headers, only the cost they report
            Ok((generated.body, reported_cost(&headers), IndexMap::new()))
        }
        Ok(CallResult::ImageEdit(mut edited)) => {
            let headers = provider_headers(&mut edited.body);
            Ok((edited.body, reported_cost(&headers), headers))
        }
        Ok(_other) => Err(DispatchError::NotBuilt {
            entry: answer.entry,
        }),
        Err(source) => Err(source),
    };
    match executed {
        Ok((reply, cost, headers)) => complete(state, answer, reply, cost, &headers).await,
        Err(source) => {
            let failure = error::dispatch_failure(&source);
            failure_response(state, &answer.data, &failure, answer.call_id).await
        }
    }
}

async fn complete(
    state: &ImageState,
    answer: &Answer<'_>,
    reply: Json,
    cost: Option<JsonValue>,
    provider: &IndexMap<String, Json>,
) -> Response {
    let hooks = state.hooks.as_ref();
    hooks.success_status(answer.call_id, Some(&answer.incoming.tasks));
    let final_body = match hooks.post_success(&answer.data, reply).await {
        Ok(body) => body,
        Err(failure) => {
            return failure_response(state, &answer.data, &failure, answer.call_id).await;
        }
    };
    let mut headers = route_headers(state, answer, cost, provider);
    headers.extend(hooks.response_headers(&answer.data, &final_body).await);
    (StatusCode::OK, headers, AxumJson(final_body)).into_response()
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

// Only the internal provider response carries _hidden_params. Remove it before the hooks and public body.
fn provider_headers(reply: &mut Json) -> IndexMap<String, Json> {
    if let Json::Object(body) = reply
        && let Some(Json::Object(mut hidden)) = body.shift_remove("_hidden_params")
        && let Some(Json::Object(headers)) = hidden.shift_remove("additional_headers")
    {
        return headers;
    }
    IndexMap::new()
}

fn reported_cost(headers: &IndexMap<String, Json>) -> Option<JsonValue> {
    if let Some(Json::Number(cost)) = headers.get(RESPONSE_COST_HEADER) {
        return Some(JsonValue::Number(cost.clone()));
    }
    None
}

// image_endpoints calls get_custom_headers with the deployment's identity as the response's hidden params
fn route_headers(
    state: &ImageState,
    answer: &Answer<'_>,
    cost: Option<JsonValue>,
    provider: &IndexMap<String, Json>,
) -> HeaderMap {
    let mut hidden = JsonMap::new();
    hidden.insert(
        String::from("model_id"),
        JsonValue::String(answer.deployment.model_id.clone()),
    );
    hidden.insert(
        String::from("api_base"),
        JsonValue::String(answer.deployment.api_base.clone()),
    );
    let key = KeyHeaderView::from_key(&answer.incoming.auth).unwrap_or_default();
    let mut input = header_input(key, Some(answer.call_id), &hidden, &answer.data, cost);
    input.version = Some(env!("CARGO_PKG_VERSION").to_owned());
    // base_process_llm_request spreads the provider's additional_headers into get_custom_headers
    for (name, value) in provider {
        if let Ok(text) = serde_json::to_value(value) {
            input.extra.push((name.clone(), text));
        }
    }
    custom_headers(&input, state.detailed_timing)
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
