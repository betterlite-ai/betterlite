use std::sync::Arc;

use axum::Json as JsonBody;
use axum::body::Bytes;
use axum::extract::{Path, Request, State};
use axum::response::{IntoResponse as _, Response};
use betterlite_core::api::api_boundaries::ApiLimitError;
use betterlite_core::api::request_destination::RequestData;
use betterlite_error::proxy_error_types::common::CommonProxyErrors;
use betterlite_models::decisions::Json;

use super::ObjectState;
use super::failure::{self as failure_response, HandledFailure, RouteFailure};
use super::headers::success_headers;
use super::hooks::{FailureCall, ObjectHooks};
use super::objects::{ObjectOperation, ObjectReply};
use super::preparation;
use crate::api::assistant_dispatch::body::{AssistantBodyError, decode_assistant_body};
use crate::api::request_intake::IntakeCaller;
use crate::auth::body_buffering::{self, BufferError};
use crate::auth::failures::{body_too_large_response, unreadable_body_response};

// get_assistants: the body is read and dropped, and no pagination field reaches the data dict
pub(super) async fn list(
    State(state): State<Arc<ObjectState>>,
    caller: IntakeCaller,
    request: Request,
) -> Response {
    let body = read_request_body(request).await;
    match body {
        Ok(_discarded) => prepare_and_serve(&state, &caller, ObjectOperation::List, None).await,
        Err(response) => response,
    }
}

async fn read_request_body(request: Request) -> Result<Bytes, Response> {
    let limit = body_buffering::max_body_bytes(&request);
    match body_buffering::read_body(request.into_body(), limit).await {
        Ok(body) => Ok(body),
        Err(BufferError::TooLarge { observed }) => Err(body_too_large_response(observed, limit)),
        Err(BufferError::Unreadable(_error)) => Err(unreadable_body_response()),
    }
}

// create_assistant: only this handler decodes the body, through B2489's strict decoder
pub(super) async fn create(
    State(state): State<Arc<ObjectState>>,
    caller: IntakeCaller,
    request: Request,
) -> Response {
    let body = match read_request_body(request).await {
        Ok(body) => body,
        Err(response) => return response,
    };
    let decoded = match decode_assistant_body(&body, &state.limits) {
        Ok(decoded) => decoded,
        Err(AssistantBodyError::Limits(error)) => return limit_response(&error),
        Err(error) => {
            return decode_failure(
                &state,
                &caller,
                &Json::Object(RequestData::new()),
                error.to_string(),
            )
            .await;
        }
    };
    let fields = match decoded {
        Json::Object(fields) => fields,
        // add_litellm_data_to_request reads "weights" off the decoded value before it reads anything else
        value @ (Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_)) => {
            return decode_failure(&state, &caller, &value, pop_failure(&value)).await;
        }
    };
    let hook_data = Json::Object(fields);
    match preparation::prepare(&caller, &body) {
        Ok(data) => serve(&state, &caller, ObjectOperation::Create, None, data).await,
        Err(failure) => {
            fail(
                &state,
                &caller,
                ObjectOperation::Create,
                &hook_data,
                &failure,
            )
            .await
        }
    }
}

// The hook sees the data the handler held when the body failed: {} before decoding, the decoded value after.
async fn decode_failure(
    state: &ObjectState,
    caller: &IntakeCaller,
    data: &Json,
    message: String,
) -> Response {
    fail(
        state,
        caller,
        ObjectOperation::Create,
        data,
        &HandledFailure::Raised(RouteFailure::plain(message)),
    )
    .await
}

// delete_assistant: the body is never read, so its fields can never override the path id
pub(super) async fn delete(
    State(state): State<Arc<ObjectState>>,
    caller: IntakeCaller,
    Path(assistant_id): Path<String>,
) -> Response {
    prepare_and_serve(
        &state,
        &caller,
        ObjectOperation::Delete,
        Some(assistant_id.as_str()),
    )
    .await
}

async fn prepare_and_serve(
    state: &ObjectState,
    caller: &IntakeCaller,
    operation: ObjectOperation,
    assistant_id: Option<&str>,
) -> Response {
    match preparation::prepare(caller, &[]) {
        Ok(data) => serve(state, caller, operation, assistant_id, data).await,
        Err(failure) => {
            let hook_data = Json::Object(RequestData::new());
            fail(state, caller, operation, &hook_data, &failure).await
        }
    }
}

// The steps after preparation: the router check, the dispatcher call, then the success or failure tail.
async fn serve(
    state: &ObjectState,
    caller: &IntakeCaller,
    operation: ObjectOperation,
    assistant_id: Option<&str>,
    data: RequestData,
) -> Response {
    let Some(server) = caller.server.as_deref() else {
        let hook_data = Json::Object(data);
        return fail(
            state,
            caller,
            operation,
            &hook_data,
            &HandledFailure::Raised(RouteFailure::plain(String::from(
                "the assistant route is not attached to the server",
            ))),
        )
        .await;
    };
    let hook_data = Json::Object(data.clone());
    if server.executor.deployments.is_empty() {
        return no_router_failure(state, caller, operation, &hook_data).await;
    }
    match state.objects.call(operation, &data, assistant_id).await {
        Ok(reply) => succeed(state, caller, operation, &data, reply).await,
        Err(failure) => fail(state, caller, operation, &hook_data, &failure).await,
    }
}

async fn no_router_failure(
    state: &ObjectState,
    caller: &IntakeCaller,
    operation: ObjectOperation,
    data: &Json,
) -> Response {
    let mut detail = RequestData::new();
    detail.insert(
        String::from("error"),
        Json::Text(CommonProxyErrors::NoLlmRouter.as_str().to_owned()),
    );
    let envelope = Json::Object(detail);
    fail(
        state,
        caller,
        operation,
        data,
        &HandledFailure::Http {
            status: 500_u16,
            detail: envelope,
        },
    )
    .await
}

async fn succeed(
    state: &ObjectState,
    caller: &IntakeCaller,
    operation: ObjectOperation,
    data: &RequestData,
    reply: ObjectReply,
) -> Response {
    schedule_status(state, caller, &call_id_text(data));
    let key = caller
        .auth
        .as_ref()
        .and_then(|auth| auth.principal.source_key.0.as_ref());
    match success_headers(state, key, data, &reply.hidden) {
        Ok(headers) => {
            let mut response = JsonBody(reply.record).into_response();
            response.headers_mut().extend(headers);
            response
        }
        Err(failure) => {
            let hook_data = Json::Object(data.clone());
            fail(state, caller, operation, &hook_data, &failure).await
        }
    }
}

async fn fail(
    state: &ObjectState,
    caller: &IntakeCaller,
    operation: ObjectOperation,
    data: &Json,
    failure: &HandledFailure,
) -> Response {
    let key = caller
        .auth
        .as_ref()
        .and_then(|auth| auth.principal.source_key.0.as_ref());
    state
        .hooks
        .post_call_failure_hook(
            key,
            FailureCall {
                data,
                exception: failure,
            },
        )
        .await;
    tracing::error!(
        "litellm.proxy.proxy_server.{}(): Exception occured - {}",
        operation.function(),
        failure.message()
    );
    tracing::debug!("Traceback (most recent call last):\n{}", failure.message());
    failure_response::legacy_response(failure, operation == ObjectOperation::List)
}

// asyncio.create_task(update_request_status(...)) on the server-owned tracker
fn schedule_status(state: &ObjectState, caller: &IntakeCaller, call_id: &str) {
    let hooks: Arc<dyn ObjectHooks> = Arc::clone(&state.hooks);
    let owned_call_id = call_id.to_owned();
    let Some(tasks) = caller.tasks.as_ref() else {
        hooks.update_request_status(&owned_call_id, "success");
        return;
    };
    let _task = tasks.spawn(async move {
        hooks.update_request_status(&owned_call_id, "success");
    });
}

// data.get("litellm_call_id", "")
fn call_id_text(data: &RequestData) -> String {
    match data.get("litellm_call_id") {
        Some(Json::Text(text)) => text.clone(),
        Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_))
        | None => String::new(),
    }
}

// add_litellm_data_to_request's own failure keeps the body size rejection B003 answers with
fn limit_response(error: &ApiLimitError) -> Response {
    match error {
        ApiLimitError::JsonTooLarge { observed, limit }
        | ApiLimitError::EventTooLarge { observed, limit }
        | ApiLimitError::TooManyItems { observed, limit } => {
            body_too_large_response(*observed, *limit)
        }
    }
}

// str() of CPython's failure when add_litellm_data_to_request pops "weights" off a non-mapping body
fn pop_failure(value: &Json) -> String {
    match value {
        Json::Null => String::from("'NoneType' object has no attribute 'pop'"),
        Json::Bool(_) => String::from("'bool' object has no attribute 'pop'"),
        Json::Number(number) if number.is_f64() => {
            String::from("'float' object has no attribute 'pop'")
        }
        Json::Number(_) => String::from("'int' object has no attribute 'pop'"),
        Json::Text(_) => String::from("'str' object has no attribute 'pop'"),
        Json::List(_) => String::from("pop expected at most 1 argument, got 2"),
        Json::Object(_) => String::from("'dict' object has no attribute 'pop'"),
    }
}
