use std::collections::BTreeMap;
use std::sync::Arc;

use axum::Json;
use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse as _, Response};
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::api_boundaries::ApiLimitError;
use betterlite_models::decisions::Json;
use betterlite_openai::threads::records::ThreadRecord;
use serde::Serialize;

use crate::api::assistant_dispatch::operation::AssistantOperation;
use crate::api::request_intake::IntakeCaller;

use super::body::{self, BodyFailure};
use super::error::{self, CallFailure};
use super::headers::{self, json_map};
use super::ports::{
    FailureCall, HttpFailure, PrepareFailure, ThreadCall, ThreadOutcome, ThreadReply,
};
use super::state::ThreadRouteState;

// The body each handler reads: create_thread reads and discards it, the two reads never touch it,
// and add_messages decodes it strictly.
enum BodyInput {
    Discard,
    Empty,
    Json(Bytes),
}

pub(crate) async fn create_thread(
    State(state): State<Arc<ThreadRouteState>>,
    caller: IntakeCaller,
    _body: Bytes,
) -> Response {
    serve(
        state,
        caller,
        AssistantOperation::CreateThread,
        None,
        BodyInput::Discard,
    )
    .await
}

pub(crate) async fn get_thread(
    State(state): State<Arc<ThreadRouteState>>,
    Path(thread_id): Path<String>,
    caller: IntakeCaller,
) -> Response {
    serve(
        state,
        caller,
        AssistantOperation::GetThread,
        Some(thread_id),
        BodyInput::Empty,
    )
    .await
}

pub(crate) async fn add_message(
    State(state): State<Arc<ThreadRouteState>>,
    Path(thread_id): Path<String>,
    caller: IntakeCaller,
    body: Bytes,
) -> Response {
    serve(
        state,
        caller,
        AssistantOperation::CreateMessage,
        Some(thread_id),
        BodyInput::Json(body),
    )
    .await
}

pub(crate) async fn list_messages(
    State(state): State<Arc<ThreadRouteState>>,
    Path(thread_id): Path<String>,
    caller: IntakeCaller,
) -> Response {
    serve(
        state,
        caller,
        AssistantOperation::ListMessages,
        Some(thread_id),
        BodyInput::Empty,
    )
    .await
}

#[allow(
    clippy::too_many_lines,
    reason = "the four handlers share one linear pipeline: decode, prepare, router check, call, answer"
)]
async fn serve(
    state: Arc<ThreadRouteState>,
    caller: IntakeCaller,
    operation: AssistantOperation,
    thread_id: Option<String>,
    input: BodyInput,
) -> Response {
    let mut data: BTreeMap<String, Json> = BTreeMap::new();
    let prep_body: &[u8] = match &input {
        BodyInput::Discard | BodyInput::Empty => &[],
        BodyInput::Json(bytes) => {
            match body::decode(bytes, &state.limits) {
                Ok(Json::Object(fields)) => data = fields.into_iter().collect(),
                Ok(
                    Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_),
                ) => {
                    data = BTreeMap::new();
                }
                Err(BodyFailure::Plain(failure)) => {
                    return failure_answer(&state, failure, &data).await;
                }
                Err(BodyFailure::Limited(limit)) => {
                    let message = limit.to_string();
                    return limited_answer(&state, limit, &message, &data).await;
                }
            }
            bytes
        }
    };
    match state.prepare.decorate(&caller, prep_body) {
        Ok(decorated) => data = decorated,
        Err(failure) => {
            let message = failure.message.clone();
            return prepared_answer(&state, failure, &message, &data).await;
        }
    }
    if !state.router_configured {
        let failure = CallFailure::http(HttpFailure {
            status: 500,
            message: String::from("{'error': 'No models configured on proxy'}"),
        });
        return failure_answer(&state, failure, &data).await;
    }
    let call = ThreadCall {
        operation,
        data: data.clone(),
        thread_id,
    };
    match state.calls.call(call).await {
        Ok(reply) => success_answer(&state, &caller, &data, reply).await,
        Err(failure) => failure_answer(&state, failure, &data).await,
    }
}

async fn success_answer(
    state: &ThreadRouteState,
    caller: &IntakeCaller,
    data: &BTreeMap<String, Json>,
    reply: ThreadReply,
) -> Response {
    let ThreadReply { outcome, hidden } = reply;
    let body = match success_body(outcome) {
        Ok(body) => body,
        Err(failure) => return failure_answer(state, failure, data).await,
    };
    state.hooks.success(&call_id(data));
    let headers = headers::response_headers(state, caller, data, &hidden);
    (StatusCode::OK, headers, Json(body)).into_response()
}

// The wrapper's record as FastAPI serializes it: the SDK's Thread adds tool_resources to the stored record.
fn success_body(outcome: ThreadOutcome) -> Result<JsonValue, CallFailure> {
    match outcome {
        ThreadOutcome::Thread(Some(record)) => thread_response(record),
        ThreadOutcome::Thread(None) => Ok(JsonValue::Null),
        ThreadOutcome::Message(message) => serialized(&message),
        ThreadOutcome::Messages(page) => serialized(&page),
    }
}

fn thread_response(record: ThreadRecord) -> Result<JsonValue, CallFailure> {
    let mut value = serialized(&record)?;
    if let JsonValue::Object(fields) = &mut value {
        fields.insert(String::from("tool_resources"), JsonValue::Null);
    }
    Ok(value)
}

fn serialized<T>(value: &T) -> Result<JsonValue, CallFailure>
where
    T: Serialize,
{
    serde_json::to_value(value).map_err(|error| {
        CallFailure::plain(format!(
            "the assistant record cannot be serialized: {error}"
        ))
    })
}

fn call_id(data: &BTreeMap<String, Json>) -> String {
    match data.get("litellm_call_id") {
        Some(Json::Text(text)) => text.clone(),
        Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_))
        | None => String::new(),
    }
}

async fn failure_answer(
    state: &ThreadRouteState,
    failure: CallFailure,
    data: &BTreeMap<String, Json>,
) -> Response {
    tracing::error!(error = %failure.message, "assistant thread handler failed");
    tracing::debug!(
        traceback = %std::backtrace::Backtrace::capture(),
        "assistant thread handler traceback"
    );
    let request_data = json_map(data);
    if let Some(http) = state
        .hooks
        .failure(FailureCall {
            message: &failure.message,
            data: &request_data,
        })
        .await
    {
        return error::render_http(&http);
    }
    error::render(&failure)
}

async fn prepared_answer(
    state: &ThreadRouteState,
    failure: PrepareFailure,
    message: &str,
    data: &BTreeMap<String, Json>,
) -> Response {
    tracing::error!(error = %message, "assistant thread request preparation failed");
    let request_data = json_map(data);
    if let Some(http) = state
        .hooks
        .failure(FailureCall {
            message,
            data: &request_data,
        })
        .await
    {
        return error::render_http(&http);
    }
    error::render_prepare(&failure)
}

#[cfg_attr(test, mutants::skip)]
async fn limited_answer(
    state: &ThreadRouteState,
    limit: ApiLimitError,
    message: &str,
    data: &BTreeMap<String, Json>,
) -> Response {
    tracing::error!(error = %message, "assistant thread request body exceeded its limit");
    let request_data = json_map(data);
    if let Some(http) = state
        .hooks
        .failure(FailureCall {
            message,
            data: &request_data,
        })
        .await
    {
        return error::render_http(&http);
    }
    error::render_limit(limit)
}
