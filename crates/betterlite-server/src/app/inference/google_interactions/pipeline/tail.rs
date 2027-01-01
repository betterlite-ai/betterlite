use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::SystemTime;

use axum::Json as AxumJson;
use axum::http::{HeaderMap, StatusCode, request::Parts};
use axum::response::{IntoResponse as _, Response};
use betterlite_auth::auth_request_policy::bytes::check_response_size;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::settings::JsonValue;
use betterlite_logging::logging_state::LoggingState;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::openai_base_config::Object as JsonMap;
use futures_util::stream::BoxStream;
use futures_util::{StreamExt as _, TryStreamExt as _};

use crate::api::anthropic_messages_routes::errors::answer::sse_wrap_failure;
use crate::api::anthropic_messages_routes::restamp::override_model;
use crate::api::llm_api_exception::LlmApiFailure;
use crate::api::response_tail::{finish_body, header_cost, header_view};
use crate::app::inference::chat_stream::CLIENT_MODEL_KEY;
use crate::app::inference::chat_stream::logging::{
    ChatRequestLogging, LoggedRequest, disconnect_cleanup,
};
use crate::app::inference::google_interactions::stream::reparsed;
use crate::app::inference::json_tail::{
    LoggedTail, PipelineError, TailCall, hooked_headers, success_headers,
};
use crate::app::inference::stream_generator::stream_generator;
use crate::data_generator_select::{AsyncDataGenerator as _, GeneratorInput};
use crate::first_byte_sse::{ProducedResponse, open_sse_before_first_byte};
use crate::messages_first_chunk::answer::first_chunk_answer;
use crate::proxy_logging::state::route_hooks::post_call_success_hook;
use crate::shared_stream::call::{SharedSource, StreamAbort};
use crate::shared_stream::sse::Emitted;
use crate::sse_data_generator::types::StreamSource;
use crate::sse_error_frames::SseFailure;
use crate::state::ServerState;
use crate::state::logging_wiring::Slot;
use crate::stream_cleanup::ports::RequestLogging;

const HIDDEN_PARAMS: &str = "_hidden_params";

pub(super) struct Caller<'call> {
    pub(super) key: &'call UserAPIKeyAuth,
    pub(super) request: &'call Parts,
    pub(super) client_model: Option<&'call str>,
    pub(super) version: &'call str,
    pub(super) logging: &'call Arc<Mutex<LoggingState>>,
}

fn logged_tail<'call>(
    state: &'call ServerState,
    call: &'call Caller<'call>,
    call_id: &'call str,
) -> Result<LoggedTail<'call>, PipelineError> {
    let view = header_view(&call.logging.lock().unwrap_or_else(PoisonError::into_inner))?;
    Ok(LoggedTail {
        call: TailCall {
            state,
            key: call.key,
            request: call.request,
            call_id: Some(call_id),
            version: call.version,
        },
        logging: view,
        unbilled: false,
    })
}

pub(super) async fn json_tail(
    state: &ServerState,
    call: &Caller<'_>,
    data: &mut JsonMap,
    call_id: &str,
    mut body: JsonMap,
    hidden: JsonMap,
) -> Result<Response, LlmApiFailure> {
    let tail = logged_tail(state, call, call_id)?;
    body.insert(HIDDEN_PARAMS.to_owned(), JsonValue::Object(hidden.clone()));
    let mut answered = post_call_success_hook(
        &state.shared.proxy_logging,
        data,
        call.key,
        JsonValue::Object(body),
    )
    .await?;
    let mut current = hidden;
    if let Some(JsonValue::Object(updated)) = answered.get(HIDDEN_PARAMS) {
        current.extend(updated.clone());
    }
    let cost = header_cost(&current, data);
    let custom = success_headers(&tail, data, &current, cost)?;
    if let JsonValue::Object(fields) = &mut answered {
        override_model(fields, &current, data, call.client_model);
        finish_body(fields, data);
    }
    let headers = hooked_headers(&tail.call, data, &answered, custom).await;
    let encoded = serde_json::to_vec(&answered).map_err(PipelineError::from)?;
    let policy = &state.config.sections.auth_request_policy;
    check_response_size(&encoded, policy.max_response_size_mb)
        .map_err(|error| LlmApiFailure::Proxy(Box::new(error.into_proxy_exception())))?;
    let mut response = (StatusCode::OK, AxumJson(answered)).into_response();
    response.headers_mut().extend(headers);
    Ok(response)
}

fn request_logging(
    state: &Arc<ServerState>,
    logging: &Arc<Mutex<LoggingState>>,
) -> Result<Arc<dyn RequestLogging>, PipelineError> {
    let wiring = Slot::wiring(state).map_err(|error| PipelineError::Wiring(Box::new(error)))?;
    let logged = LoggedRequest {
        state: Arc::clone(logging),
        parking: None,
        success: Arc::clone(&wiring.success),
    };
    Ok(Arc::new(ChatRequestLogging {
        logged: Some(logged),
        tracker: state.shared.http.tracker.clone(),
        now: SystemTime::now,
    }))
}

async fn first_response(
    state: &ServerState,
    emitted: BoxStream<'static, Result<Emitted, StreamAbort>>,
    headers: HeaderMap,
) -> Response {
    let include_call_id = state
        .config
        .sections
        .error_body_call_id
        .include_call_id_in_error_body;
    let produced = first_chunk_answer(emitted, headers, None, include_call_id).await;
    open_sse_before_first_byte(
        Box::pin(async move { Ok::<ProducedResponse, SseFailure>(produced) }),
        None,
        "text/event-stream",
        None,
    )
    .await
    .unwrap_or_else(|error| sse_wrap_failure(&error))
}

pub(super) async fn stream_tail(
    state: &Arc<ServerState>,
    call: &Caller<'_>,
    data: &JsonMap,
    call_id: &str,
    (source, hidden): (SharedSource, JsonMap),
) -> Result<Response, LlmApiFailure> {
    let tail = logged_tail(state, call, call_id)?;
    let cost = hidden.get("response_cost").cloned();
    let custom = success_headers(&tail, data, &hidden, cost)?;
    let headers = hooked_headers(&tail.call, data, &JsonValue::Null, custom).await;
    let logging = request_logging(state, call.logging)?;
    let cleanup = disconnect_cleanup(state, logging, call_id);
    let generator = stream_generator(state, Arc::new(cleanup), None).await;
    let carried = serde_json::from_value::<JsonObject>(JsonValue::Object(hidden))
        .map_err(PipelineError::from)?;
    let mut request_data: BTreeMap<String, JsonValue> = data.clone().into_iter().collect();
    if let Some(model) = call.client_model.filter(|model| !model.is_empty()) {
        request_data.insert(CLIENT_MODEL_KEY.to_owned(), JsonValue::from(model));
    }
    let frames = generator.generate(GeneratorInput {
        response: StreamSource {
            items: source.items.map_ok(reparsed).boxed(),
            hidden: carried,
            snapshot: source.snapshot,
        },
        key: call.key.clone(),
        request_data,
        request: Some(call.request.clone()),
        responses_stream_errors: false,
    });
    let emitted = frames
        .map(|item| {
            item.map(Emitted::Frame).map_err(|error| StreamAbort {
                status: 500,
                detail: error.to_string(),
            })
        })
        .boxed();
    Ok(first_response(state, emitted, headers).await)
}
