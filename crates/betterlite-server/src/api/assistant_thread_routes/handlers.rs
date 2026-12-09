use std::backtrace::Backtrace;
use std::collections::BTreeMap;
use std::sync::Arc;

use axum::Json as AxumJson;
use axum::body::Bytes;
use axum::extract::rejection::PathRejection;
use axum::extract::{FromRequestParts, MatchedPath, Path, State};
use axum::http::request::Parts;
use axum::http::{Method, StatusCode};
use axum::response::{IntoResponse as _, Response};
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::api_boundaries::{ApiLimitError, ApiLimits};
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

// The collection discards the body, the two reads never touch it, and add_messages decodes it strictly.
enum BodyInput {
    Discard,
    Empty,
    Json(Bytes),
}

// The wrapper a route and method name, as FastAPI's decorators pair them.
enum ThreadEndpoint {
    CreateThread,
    GetThread,
    CreateMessage,
    ListMessages,
}

struct ThreadRoute {
    endpoint: ThreadEndpoint,
    thread_id: Option<String>,
}

impl<S> FromRequestParts<S> for ThreadRoute
where
    S: Send + Sync,
{
    type Rejection = PathRejection;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, Self::Rejection> {
        let messages = parts
            .extensions
            .get::<MatchedPath>()
            .is_some_and(|path| path.as_str().ends_with("/messages"));
        let thread_id = Option::<Path<String>>::from_request_parts(parts, state).await?;
        let endpoint = if parts.method == Method::POST {
            if messages {
                ThreadEndpoint::CreateMessage
            } else {
                ThreadEndpoint::CreateThread
            }
        } else if messages {
            ThreadEndpoint::ListMessages
        } else {
            ThreadEndpoint::GetThread
        };
        Ok(Self {
            endpoint,
            thread_id: thread_id.map(|path| path.0),
        })
    }
}

pub(crate) async fn handle(
    State(state): State<Arc<ThreadRouteState>>,
    route: ThreadRoute,
    caller: IntakeCaller,
    body: Bytes,
) -> Response {
    let (operation, input) = match route.endpoint {
        ThreadEndpoint::CreateMessage => (AssistantOperation::CreateMessage, BodyInput::Json(body)),
        ThreadEndpoint::CreateThread => (AssistantOperation::CreateThread, BodyInput::Discard),
        ThreadEndpoint::ListMessages => (AssistantOperation::ListMessages, BodyInput::Empty),
        ThreadEndpoint::GetThread => (AssistantOperation::GetThread, BodyInput::Empty),
    };
    serve(state, caller, operation, route.thread_id, input).await
}

enum FailureKind {
    Call(CallFailure),
    Prepare(PrepareFailure),
    Limited(ApiLimitError),
}

impl FailureKind {
    fn text(&self) -> String {
        match self {
            Self::Call(failure) => failure.message.clone(),
            Self::Prepare(failure) => failure.message.clone(),
            Self::Limited(failure) => failure.to_string(),
        }
    }
}

async fn serve(
    state: Arc<ThreadRouteState>,
    caller: IntakeCaller,
    operation: AssistantOperation,
    thread_id: Option<String>,
    input: BodyInput,
) -> Response {
    let (mut data, prep_body) = match decoded_body(input, &state.limits) {
        Ok(decoded) => decoded,
        Err(failure) => return failure_answer(&state, failure, &BTreeMap::new()).await,
    };
    match state.prepare.decorate(&caller, &prep_body) {
        Ok(decorated) => data = decorated,
        Err(failure) => {
            return failure_answer(&state, FailureKind::Prepare(failure), &data).await;
        }
    }
    if !state.router_configured {
        let failure = CallFailure::http(HttpFailure {
            status: 500,
            message: String::from("{'error': 'No models configured on proxy'}"),
        });
        return failure_answer(&state, FailureKind::Call(failure), &data).await;
    }
    let call = ThreadCall {
        operation,
        data: data.clone(),
        thread_id,
    };
    match state.calls.call(call).await {
        Ok(reply) => success_answer(&state, &caller, &data, reply).await,
        Err(failure) => failure_answer(&state, FailureKind::Call(failure), &data).await,
    }
}

// The strict decode add_messages needs, or the empty data and body the three body-less routes take.
fn decoded_body(
    input: BodyInput,
    limits: &ApiLimits,
) -> Result<(BTreeMap<String, Json>, Bytes), FailureKind> {
    match input {
        BodyInput::Discard | BodyInput::Empty => Ok((BTreeMap::new(), Bytes::new())),
        BodyInput::Json(bytes) => match body::decode(&bytes, limits) {
            Ok(Json::Object(fields)) => Ok((fields.into_iter().collect(), bytes)),
            Ok(Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_)) => {
                Ok((BTreeMap::new(), bytes))
            }
            Err(BodyFailure::Plain(failure)) => Err(FailureKind::Call(failure)),
            Err(BodyFailure::Limited(limit)) => Err(FailureKind::Limited(limit)),
        },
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
        Err(failure) => return failure_answer(state, FailureKind::Call(failure), data).await,
    };
    state.hooks.success(&call_id(data));
    let headers = headers::response_headers(state, caller, data, &hidden);
    (StatusCode::OK, headers, AxumJson(body)).into_response()
}

// The wrapper's record as FastAPI serializes it: the SDK's Thread adds tool_resources to the stored record.
fn success_body(outcome: ThreadOutcome) -> Result<JsonValue, CallFailure> {
    match outcome {
        ThreadOutcome::Thread(Some(record)) => thread_response(&record),
        ThreadOutcome::Thread(None) => Ok(JsonValue::Null),
        ThreadOutcome::Message(message) => serialized(&message),
        ThreadOutcome::Messages(page) => serialized(&page),
    }
}

fn thread_response(record: &ThreadRecord) -> Result<JsonValue, CallFailure> {
    let mut value = serialized(record)?;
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
    failure: FailureKind,
    data: &BTreeMap<String, Json>,
) -> Response {
    let message = failure.text();
    tracing::error!(error = %message, "assistant thread handler failed");
    tracing::debug!(
        traceback = %Backtrace::capture(),
        "assistant thread handler traceback"
    );
    let request_data = json_map(data);
    if let Some(http) = state
        .hooks
        .failure(FailureCall {
            message: &message,
            data: &request_data,
        })
        .await
    {
        return error::render_http(&http);
    }
    match failure {
        FailureKind::Call(call_failure) => error::render(&call_failure),
        FailureKind::Prepare(prepare_failure) => error::render_prepare(&prepare_failure),
        FailureKind::Limited(limit_failure) => error::render_limit(limit_failure),
    }
}
