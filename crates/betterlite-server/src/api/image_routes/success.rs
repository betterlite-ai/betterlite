use std::time::{SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use axum::Json as AxumJson;
use axum::http::HeaderMap;
use axum::http::StatusCode;
use axum::response::{IntoResponse as _, Response};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::settings::JsonValue;
use betterlite_context::call_context::{CallContext, CallInputs};
use betterlite_core::dispatch::error::DispatchError;
use betterlite_core::operation::image_generation::ImageRouteFailure;
use betterlite_core::operation::{CallResult, Operation};
use betterlite_models::decisions::Json;
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_openai::openai_base_config::Object as JsonMap;
use indexmap::IndexMap;
use tokio_util::task::TaskTracker;
use uuid::Uuid;

use crate::api::response_tail::header_input;
use crate::custom_headers::{custom_headers, input::KeyHeaderView};

use super::ImageState;
use super::error;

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
        response: Json,
    ) -> Result<Json, ImageRouteFailure> {
        Ok(response)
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
    pub(super) auth: &'call UserAPIKeyAuth,
    pub(super) deployment: &'call ChatDeployment,
    pub(super) data: JsonMap,
    pub(super) call_id: &'call str,
    pub(super) tasks: &'call TaskTracker,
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
    let reply = match state.dispatch.execute(operation, &context).await {
        Ok(CallResult::ImageGeneration(generated)) => generated.body,
        Ok(CallResult::ImageEdit(edited)) => edited.body,
        Ok(_other) => {
            let failure = error::dispatch_failure(DispatchError::NotBuilt {
                entry: answer.entry,
            });
            return failure_response(state, &answer.data, &failure, answer.call_id).await;
        }
        Err(source) => {
            let failure = error::dispatch_failure(source);
            return failure_response(state, &answer.data, &failure, answer.call_id).await;
        }
    };
    complete(state, answer, &reply).await
}

async fn complete(state: &ImageState, answer: &Answer<'_>, reply: &Json) -> Response {
    let body = match serde_json::to_value(reply)
        .map(|value| serde_json::from_value(value).unwrap_or(Json::Null))
    {
        Ok(body) => body,
        Err(source) => {
            let failure = error::provider_failure(500, source.to_string());
            return failure_response(state, &answer.data, &failure, answer.call_id).await;
        }
    };
    let hooks = state.hooks.as_ref();
    hooks.success_status(answer.call_id, Some(answer.tasks));
    let final_body = match hooks.post_success(&answer.data, body).await {
        Ok(body) => body,
        Err(failure) => {
            return failure_response(state, &answer.data, &failure, answer.call_id).await;
        }
    };
    let mut headers = route_headers(
        state,
        answer.auth,
        answer.deployment,
        &answer.data,
        answer.call_id,
    );
    headers.extend(hooks.response_headers(&answer.data, &final_body).await);
    let value = serde_json::to_value(&final_body).unwrap_or(JsonValue::Null);
    (StatusCode::OK, headers, AxumJson(value)).into_response()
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

// image_endpoints calls get_custom_headers with the deployment's identity as the response's hidden params
fn route_headers(
    state: &ImageState,
    auth: &UserAPIKeyAuth,
    deployment: &ChatDeployment,
    data: &JsonMap,
    call_id: &str,
) -> HeaderMap {
    let hidden = JsonMap::from_iter([
        (
            String::from("model_id"),
            JsonValue::String(deployment.model_id.clone()),
        ),
        (
            String::from("api_base"),
            JsonValue::String(deployment.api_base.clone()),
        ),
    ]);
    let key = KeyHeaderView::from_key(auth).unwrap_or_default();
    let mut input = header_input(key, Some(call_id), &hidden, data, None);
    input.version = Some(env!("CARGO_PKG_VERSION").to_owned());
    custom_headers(&input, state.detailed_timing)
}

// the trusted call id, model, prompt and messages are route fields; everything else reaches the SDK as optional params
pub(super) fn optional_fields(data: &JsonMap) -> IndexMap<String, Json> {
    data.iter()
        .filter(|(name, _value)| {
            !matches!(
                name.as_str(),
                "model" | "prompt" | "messages" | "litellm_call_id"
            )
        })
        .map(|(name, value)| {
            (
                name.clone(),
                serde_json::from_value(value.clone()).unwrap_or(Json::Null),
            )
        })
        .collect()
}

pub(super) fn now_seconds() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| i64::try_from(elapsed.as_secs()).unwrap_or(i64::MAX))
        .unwrap_or_default()
}
