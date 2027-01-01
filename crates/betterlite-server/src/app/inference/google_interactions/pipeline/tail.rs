use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

use axum::Json as AxumJson;
use axum::http::StatusCode;
use axum::http::request::Parts;
use axum::response::{IntoResponse as _, Response};
use betterlite_auth::auth_request_policy::bytes::check_response_size;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::settings::JsonValue;
use betterlite_logging::logging_state::LoggingState;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::openai_base_config::Object as JsonMap;
use futures_util::StreamExt as _;

use crate::api::anthropic_messages_routes::errors::answer::sse_wrap_failure;
use crate::api::anthropic_messages_routes::restamp::override_model;
use crate::api::llm_api_exception::LlmApiFailure;
use crate::api::response_tail::{finish_body, header_cost};
use crate::app::inference::chat_stream::CLIENT_MODEL_KEY;
use crate::app::inference::chat_stream::logging::{
    ChatRequestLogging, LoggedRequest, disconnect_cleanup,
};
use crate::app::inference::google_interactions::stream::events;
use crate::app::inference::json_tail::{PipelineError, TailCall, hooked_headers, success_headers};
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

// what the tails read off the request besides the data
pub(super) struct Caller<'call> {
    pub(super) key: &'call UserAPIKeyAuth,
    pub(super) request: &'call Parts,
    // the model the client named before an alias rewrote it
    pub(super) client_model: Option<&'call str>,
    pub(super) version: &'call str,
}

// what the streaming tail adds: the call id and the request's own logging object, which the disconnect cleanup logs on
pub(super) struct StreamTail<'call> {
    pub(super) caller: &'call Caller<'call>,
    pub(super) call_id: &'call str,
    pub(super) logging: &'call Arc<Mutex<LoggingState>>,
}

// the JSON tail of _process_llm_request: the success hook, the client's model back on the body from the hidden params it left, the custom headers and the size check
pub(super) async fn json_tail(
    state: &ServerState,
    call: &Caller<'_>,
    data: &mut JsonMap,
    call_id: &str,
    mut body: JsonMap,
    hidden: JsonMap,
) -> Result<Response, LlmApiFailure> {
    let tail = TailCall {
        state,
        key: call.key,
        request: call.request,
        call_id: Some(call_id),
        version: call.version,
    };
    body.insert(HIDDEN_PARAMS.to_owned(), JsonValue::Object(hidden.clone()));
    let mut answered = post_call_success_hook(
        &state.shared.proxy_logging,
        data,
        call.key,
        JsonValue::Object(body),
    )
    .await?;
    // getattr(response, "_hidden_params", {}) read again after the hook, over what the call returned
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
    let headers = hooked_headers(&tail, data, &answered, custom).await;
    let encoded = serde_json::to_vec(&answered).map_err(PipelineError::from)?;
    let policy = &state.config.sections.auth_request_policy;
    check_response_size(&encoded, policy.max_response_size_mb)
        .map_err(|error| LlmApiFailure::Proxy(Box::new(error.into_proxy_exception())))?;
    let mut response = (StatusCode::OK, AxumJson(answered)).into_response();
    response.headers_mut().extend(headers);
    Ok(response)
}

// the streaming branch: the headers hook with no body, and the select_data_generator stream whose first event decides between a JSON error and the stream
pub(super) async fn stream_tail(
    state: &Arc<ServerState>,
    call: &StreamTail<'_>,
    data: &JsonMap,
    source: SharedSource,
    hidden: JsonMap,
) -> Result<Response, LlmApiFailure> {
    let caller = call.caller;
    let tail = TailCall {
        state,
        key: caller.key,
        request: caller.request,
        call_id: Some(call.call_id),
        version: caller.version,
    };
    let cost = hidden.get("response_cost").cloned();
    let custom = success_headers(&tail, data, &hidden, cost)?;
    // the provider stream is no JSON document, so the hook reads the response as None
    let headers = hooked_headers(&tail, data, &JsonValue::Null, custom).await;
    let wiring = Slot::wiring(state).map_err(|error| PipelineError::Wiring(Box::new(error)))?;
    let logged = LoggedRequest {
        state: Arc::clone(call.logging),
        parking: None,
        success: Arc::clone(&wiring.success),
    };
    let logging: Arc<dyn RequestLogging> = Arc::new(ChatRequestLogging {
        logged: Some(logged),
        tracker: state.shared.http.tracker.clone(),
        now: SystemTime::now,
    });
    let cleanup = disconnect_cleanup(state, logging, call.call_id);
    let generator = stream_generator(state, Arc::new(cleanup), None).await;
    let carried = serde_json::from_value::<JsonObject>(JsonValue::Object(hidden))
        .map_err(PipelineError::from)?;
    // the streaming iterator's model restamp reads the pre-alias client model from here
    let mut request_data: BTreeMap<String, JsonValue> = data.clone().into_iter().collect();
    if let Some(model) = caller.client_model.filter(|model| !model.is_empty()) {
        request_data.insert(CLIENT_MODEL_KEY.to_owned(), JsonValue::from(model));
    }
    let frames = generator.generate(GeneratorInput {
        response: StreamSource {
            items: events(source.items),
            hidden: carried,
            snapshot: source.snapshot,
        },
        key: caller.key.clone(),
        request_data,
        request: Some(caller.request.clone()),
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
    let include_call_id = state
        .config
        .sections
        .error_body_call_id
        .include_call_id_in_error_body;
    let produced = first_chunk_answer(emitted, headers, None, include_call_id).await;
    Ok(open_sse_before_first_byte(
        Box::pin(async move { Ok::<ProducedResponse, SseFailure>(produced) }),
        None,
        "text/event-stream",
        None,
    )
    .await
    .unwrap_or_else(|error| sse_wrap_failure(&error)))
}
