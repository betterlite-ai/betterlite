use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, PoisonError};

use axum::Json as AxumJson;
use axum::Router;
use axum::body::Bytes;
use axum::extract::{Extension, Path};
use axum::http::StatusCode;
use axum::response::{IntoResponse as _, Response};
use axum::routing::post;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::assistant_keepalive::PingSetting;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_models::decisions::Json;
use betterlite_openai::chat::ChatRequest;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_openai::thread_runs::records::RunReply;
use indexmap::IndexMap;

use crate::api::assistant_dispatch::body::decode_assistant_body;
use crate::api::request_intake::IntakeCaller;
use crate::api::request_setup;
use crate::custom_headers::custom_headers;
use crate::custom_headers::input::{CustomHeadersInput, KeyHeaderView};
use crate::keepalive_interval::{DeploymentLookup, ttft_interval_for};
use crate::sse_error_frames::SseFailure;
use crate::state::ServerState;

use super::dispatch::{RunDispatch, RunDispatched};
use super::errors::ExceptionView;
use super::errors::failures::dispatch_exception;
use super::errors::inputs::{attribute_error, body_decode_exception, no_router_exception};
use super::errors::route_error;
use super::hooks::RunHookError;
use super::state::RunRouteState;

mod stream;

pub(crate) fn routes_with(run_state: Arc<RunRouteState>) -> Router {
    Router::new()
        .route("/v1/threads/{thread_id}/runs", post(run_thread))
        .route("/threads/{thread_id}/runs", post(run_thread))
        .layer(Extension(run_state))
}

// Both aliases reach one handler; only a literal true in data.stream takes the streaming branch (proxy_server.py#L13679).
async fn run_thread(
    Extension(server): Extension<Arc<ServerState>>,
    Extension(run): Extension<Arc<RunRouteState>>,
    caller: IntakeCaller,
    Path(thread_id): Path<String>,
    body: Bytes,
) -> Response {
    let call = RunCall {
        server: &server,
        caller: &caller,
        run: &run,
    };
    let key = key_of(&caller);
    let mut data = match decoded_data(&body) {
        Ok(data) => data,
        Err(view) => return call.fail(key.as_ref(), &JsonMap::new(), view).await,
    };
    let before_intake = hook_data_of(&data);
    if let Err(view) = prepare_data(&server, &caller, &body, &mut data) {
        return call.fail(key.as_ref(), &before_intake, view).await;
    }
    let hook_data = hook_data_of(&data);
    let Some(dispatch) = run.dispatch.clone() else {
        return call
            .fail(key.as_ref(), &hook_data, no_router_exception())
            .await;
    };
    if matches!(data.get("stream"), Some(Json::Bool(true))) {
        return stream::respond(&call, dispatch, thread_id, data, hook_data, key).await;
    }
    polled(&call, dispatch, thread_id, data, hook_data, key).await
}

// The failure report every path of the route shares: the hook, then the route's except.
struct RunCall<'route> {
    server: &'route ServerState,
    caller: &'route IntakeCaller,
    run: &'route Arc<RunRouteState>,
}

impl RunCall<'_> {
    // post_call_failure_hook reports the failure; its answer and any HTTPException it raises are ignored here
    async fn fail(
        &self,
        key: Option<&UserAPIKeyAuth>,
        data: &JsonMap,
        view: ExceptionView,
    ) -> Response {
        if let Err(error) = self.run.hooks.failure(key, &view, data).await {
            match error {
                RunHookError::Broken(message) => tracing::error!(
                    "post_call_failure_hook raised while reporting a run failure: {message}"
                ),
                RunHookError::Http(_http) => {}
            }
        }
        route_error(self.server, self.caller, &view)
    }
}

fn key_of(caller: &IntakeCaller) -> Option<UserAPIKeyAuth> {
    caller
        .auth
        .as_ref()
        .and_then(|auth| auth.principal.source_key.0.clone())
}

// orjson.loads, then add_litellm_data_to_request's data.pop: a non-object body is pop's AttributeError.
fn decoded_data(body: &[u8]) -> Result<BTreeMap<String, Json>, ExceptionView> {
    let decoded = decode_assistant_body(body, &ApiLimits::default())
        .map_err(|error| body_decode_exception(&error))?;
    match decoded {
        Json::Object(object) => Ok(object.into_iter().collect()),
        other => Err(attribute_error(&other)),
    }
}

// The shared request preparation; a body without an authenticated caller stays as decoded.
fn prepare_data(
    server: &ServerState,
    caller: &IntakeCaller,
    body: &Bytes,
    data: &mut BTreeMap<String, Json>,
) -> Result<(), ExceptionView> {
    if caller.auth.is_none() {
        return Ok(());
    }
    let outcome = request_setup::prepare(server, caller, &placeholder_request(), body)
        .map_err(|failure| ExceptionView::http(failure.message.clone(), failure.status.as_u16()))?;
    *data = outcome.result.data.into_iter().collect();
    Ok(())
}

// The chat edge's first stage needs a request it can replay; the run body replaces its fields.
fn placeholder_request() -> ChatRequest {
    ChatRequest {
        model: None,
        messages: Vec::new(),
        stream: false,
        stream_options: None,
        temperature: None,
        top_p: None,
        presence_penalty: None,
        frequency_penalty: None,
        choice_count: None,
        max_tokens: None,
        max_completion_tokens: None,
        seed: None,
        stop: None,
        logprobs: None,
        top_logprobs: None,
        user: None,
        service_tier: None,
        reasoning_effort: None,
        tools: None,
        tool_choice: None,
        parallel_tool_calls: None,
        response_format: None,
        fallbacks: None,
        context_window_fallbacks: None,
        content_policy_fallbacks: None,
        disable_fallbacks: None,
        passthrough: IndexMap::new(),
    }
}

fn hook_data_of(data: &BTreeMap<String, Json>) -> JsonMap {
    match serde_json::to_value(data) {
        Ok(JsonValue::Object(map)) => map,
        Ok(
            JsonValue::Null
            | JsonValue::Bool(_)
            | JsonValue::Number(_)
            | JsonValue::String(_)
            | JsonValue::Array(_),
        )
        | Err(_) => JsonMap::new(),
    }
}

// The polling answer: update_request_status is scheduled, then the shared custom headers are built.
async fn polled(
    call: &RunCall<'_>,
    dispatch: Arc<dyn RunDispatch>,
    thread_id: String,
    data: BTreeMap<String, Json>,
    hook_data: JsonMap,
    key: Option<UserAPIKeyAuth>,
) -> Response {
    let dispatched = match dispatch.dispatch(&thread_id, &data).await {
        Ok(dispatched) => dispatched,
        Err(error) => {
            return call
                .fail(key.as_ref(), &hook_data, dispatch_exception(&error))
                .await;
        }
    };
    match dispatched {
        RunDispatched::Polled(reply) => polling_response(
            call.server,
            call.run,
            key.as_ref(),
            &data,
            &hook_data,
            reply,
        ),
        RunDispatched::Streaming(_entry) => {
            let view =
                ExceptionView::plain(String::from("the polled request returned a streaming run"));
            call.fail(key.as_ref(), &hook_data, view).await
        }
    }
}

fn polling_response(
    server: &ServerState,
    run: &RunRouteState,
    key: Option<&UserAPIKeyAuth>,
    data: &BTreeMap<String, Json>,
    hook_data: &JsonMap,
    reply: Option<RunReply>,
) -> Response {
    let call_id = match data.get("litellm_call_id") {
        Some(Json::Text(text)) => text.as_str(),
        _ => "",
    };
    run.hooks.success_status(call_id);
    let key_view = key
        .and_then(|key| KeyHeaderView::from_key(key).ok())
        .unwrap_or_default();
    let model_region = key_view.allowed_model_region.clone();
    let headers = custom_headers(
        &CustomHeadersInput {
            key: key_view,
            call_id: None,
            model_id: None,
            cache_key: None,
            api_base: None,
            version: Some(env!("CARGO_PKG_VERSION").to_owned()),
            model_region,
            response_cost: None,
            hidden_params: JsonMap::new(),
            fastest_batch: None,
            request_data: hook_data.clone(),
            timeout: None,
            logging: None,
            read_timing_from_logging: false,
            extra: Vec::new(),
        },
        server.config.sections.detailed_timing,
    );
    (StatusCode::OK, headers, AxumJson(reply)).into_response()
}

// ttft_keepalive_interval: the agreed deployment interval, else the operator's global one.
pub(super) fn keepalive_interval(
    server: &ServerState,
    data: &BTreeMap<String, Json>,
) -> Option<PingSetting> {
    let global = server
        .config
        .sections
        .assistant_keepalive
        // ast-grep-ignore: no-long-names
        .sse_keepalive_ping_interval_seconds
        .clone();
    let request = serde_json::to_value(data).ok()?;
    let views = server
        .virtual_key_auth
        .central_ports
        .router
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let current = views.as_ref().and_then(|views| views.current());
    let lookup: Option<&dyn DeploymentLookup> = current
        .as_ref()
        .map(|view| -> &dyn DeploymentLookup { view });
    ttft_interval_for(lookup, &request, global.as_ref())
        .map(|interval| PingSetting::Seconds(interval.as_secs_f64()))
}

// A late failure's sanitized view: the dispatch failure produce recorded, or a reconstruction.
pub(super) fn slot_view(
    slot: &Mutex<Option<ExceptionView>>,
    failure: &SseFailure,
) -> ExceptionView {
    slot.lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone()
        .unwrap_or_else(|| ExceptionView::from_sse_failure(failure))
}
