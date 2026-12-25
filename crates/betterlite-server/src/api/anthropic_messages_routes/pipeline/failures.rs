use std::sync::{Arc, Mutex};

use axum::Json as AxumJson;
use axum::http::request::Parts;
use axum::http::{HeaderMap, StatusCode};
use axum::response::IntoResponse as _;
use betterlite_config::sections::settings::JsonValue;
use betterlite_guardrails::guardrail_base::failure::ModifyResponseFailure;
use betterlite_logging::logging_failure::FailureReport;
use betterlite_logging::logging_state::LoggingState;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::openai_base_config::Object as JsonMap;
use chrono::{DateTime, FixedOffset, Utc};
use futures_util::StreamExt as _;
use futures_util::stream;

use super::MessagesPipeline;
use super::REQUEST_ID_HEADER;
use crate::api::anthropic_messages_routes::errors::answer::{context_answer, json_answer};
use crate::api::anthropic_messages_routes::errors::blocked::{
    blocked_message, guardrail_map, guardrail_object,
};
use crate::api::anthropic_messages_routes::errors::convert::{
    converted, failure_exception, failure_text,
};
use crate::api::anthropic_messages_routes::errors::{FailureKind, MessagesFailure};
use crate::api::anthropic_messages_routes::hooks::FailureException;
use crate::api::anthropic_messages_routes::key::MessagesKey;
use crate::app::inference::failure_logging::call_exception;
use crate::first_byte_sse::ProducedResponse;
use crate::messages_call::{Context, MessagesCallError};
use crate::messages_first_chunk::answer::first_chunk_answer;
use crate::shared_stream::call::{SharedCall, SharedSource};
use crate::sse_data_generator::types::{ItemStream, StreamFailure};
use crate::stream_chunks::{ChunkKind, StreamChunk, StreamItem};

// the caller, the request data and the request's own state, None when the failure came before the call made one
pub(crate) struct FailedRequest {
    pub(crate) key: MessagesKey,
    pub(crate) data: JsonMap,
    pub(crate) logging: Option<Arc<Mutex<LoggingState>>>,
}

// what ended the call step: the failure, the request's own state, and the moment the provider call raised it when it did
pub(super) struct CallFailed {
    pub(super) failure: MessagesFailure,
    pub(super) logging: Option<Arc<Mutex<LoggingState>>>,
    // None for a refusal before the call or a during-call hook failure, which the wrapper never sees
    pub(super) failed_at: Option<DateTime<FixedOffset>>,
}

// the wrapper's except branch sees only what litellm.anthropic_messages raised; route_request's own refusals never reach it
pub(super) fn call_failure(
    error: MessagesCallError,
    data: JsonMap,
    logging: Arc<Mutex<LoggingState>>,
) -> CallFailed {
    let failed_at = match &error {
        MessagesCallError::Call(_) | MessagesCallError::Context(_) => {
            Some(Utc::now().fixed_offset())
        }
        MessagesCallError::Steps(_)
        | MessagesCallError::Blocked
        | MessagesCallError::MissingModel
        | MessagesCallError::NotFound(_)
        | MessagesCallError::UserConfig => None,
    };
    CallFailed {
        failure: MessagesFailure::from_call(error, data),
        logging: Some(logging),
        failed_at,
    }
}

// the wrapper logs the failed call on the request's state before the endpoint runs post_call_failure_hook
pub(super) async fn call_failed(
    pipeline: Arc<MessagesPipeline>,
    key: MessagesKey,
    failed: CallFailed,
    parts: Parts,
) -> ProducedResponse {
    let CallFailed {
        failure,
        logging,
        failed_at,
    } = failed;
    if let (Some(at), Some(state), Some(exit)) = (failed_at, &logging, &pipeline.failure) {
        Box::pin(exit.log_call(state, call_report(&failure.kind, at))).await;
    }
    Box::pin(fail(pipeline, key, failure, logging, parts)).await
}

// the exception the call raised, classified by its status as the failure payload and the metrics read it
fn call_report(kind: &FailureKind, failed_at: DateTime<FixedOffset>) -> FailureReport {
    let status = match kind {
        FailureKind::Ordinary(failure) => Some(failure.status),
        FailureKind::Context(context) => Some(context.status),
        FailureKind::Http { status, .. } => Some(*status),
        FailureKind::Proxy(_) | FailureKind::Blocked(_) => None,
    };
    let (message, _disconnected) = failure_text(kind);
    FailureReport {
        exception: Arc::new(call_exception(&message, status, &[])),
        traceback: String::new(),
        start_time: None,
        end_time: Some(failed_at),
    }
}

pub(super) async fn fail(
    pipeline: Arc<MessagesPipeline>,
    key: MessagesKey,
    failure: MessagesFailure,
    logging: Option<Arc<Mutex<LoggingState>>>,
    parts: Parts,
) -> ProducedResponse {
    let MessagesFailure { kind, data } = failure;
    let request = FailedRequest { key, data, logging };
    match kind {
        FailureKind::Blocked(block) => blocked(pipeline, request, block).await,
        FailureKind::Context(context) => context_error(pipeline, request, context, parts).await,
        other @ (FailureKind::Proxy(_) | FailureKind::Http { .. } | FailureKind::Ordinary(_)) => {
            generic_error(pipeline, request, other, parts).await
        }
    }
}

async fn blocked(
    pipeline: Arc<MessagesPipeline>,
    request: FailedRequest,
    block: Box<ModifyResponseFailure>,
) -> ProducedResponse {
    let FailedRequest { key, data, logging } = request;
    let request_data = guardrail_map(&block.request_data);
    if let Err(error) = pipeline
        .hooks
        .post_call_failure_hook(
            &key,
            &request_data,
            FailureException::ModifyResponse(&block),
            logging,
        )
        .await
    {
        tracing::error!(%error, "the blocked response's failure hook failed");
        return ProducedResponse::Plain(
            (StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error").into_response(),
        );
    }
    if data.get("stream") == Some(&JsonValue::Bool(true)) {
        let source = blocked_source(blocked_message(&block));
        let call = SharedCall {
            source,
            key: key.auth,
            request_data: guardrail_object(&block.request_data),
            request: None,
        };
        let body = pipeline.streams.serve(call, None, None).await;
        return first_chunk_answer(body, HeaderMap::new(), None, false).await;
    }
    ProducedResponse::Plain((StatusCode::OK, AxumJson(blocked_message(&block))).into_response())
}

async fn context_error(
    pipeline: Arc<MessagesPipeline>,
    request: FailedRequest,
    context: Context,
    parts: Parts,
) -> ProducedResponse {
    let FailedRequest { key, data, logging } = request;
    if context.status >= 500
        && pipeline
            .hooks
            .post_call_failure_hook(
                &key,
                &data,
                FailureException::Other {
                    message: &context.message,
                },
                logging,
            )
            .await
            .is_err()
    {
        return ProducedResponse::Plain(
            (StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error").into_response(),
        );
    }
    let request_id = parts
        .headers
        .get(REQUEST_ID_HEADER)
        .and_then(|value| value.to_str().ok());
    ProducedResponse::Plain(context_answer(
        context.status,
        &context.message,
        request_id,
        &pipeline.settings,
    ))
}

pub(crate) async fn generic_error(
    pipeline: Arc<MessagesPipeline>,
    request: FailedRequest,
    kind: FailureKind,
    parts: Parts,
) -> ProducedResponse {
    let FailedRequest { key, data, logging } = request;
    if let Err(error) = pipeline
        .hooks
        .post_call_failure_hook(&key, &data, failure_exception(&kind), logging)
        .await
    {
        tracing::error!(%error, "the failure hook failed while reporting an error");
        return ProducedResponse::Plain(
            (StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error").into_response(),
        );
    }
    render_error(&pipeline, key, &data, kind, &parts)
}

fn render_error(
    pipeline: &MessagesPipeline,
    key: MessagesKey,
    data: &JsonMap,
    kind: FailureKind,
    parts: &Parts,
) -> ProducedResponse {
    let call_id = data
        .get("litellm_call_id")
        .and_then(JsonValue::as_str)
        .map(str::to_owned);
    let (text, disconnected) = failure_text(&kind);
    pipeline
        .settings
        .diagnostics
        .log_exception(call_id.as_deref(), &text, disconnected);
    let Some((exception, class_name)) = converted(
        kind,
        key.headers,
        call_id.as_deref(),
        data,
        &pipeline.settings,
    ) else {
        return ProducedResponse::Plain(
            (StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error").into_response(),
        );
    };
    let request_id = parts
        .headers
        .get(REQUEST_ID_HEADER)
        .and_then(|value| value.to_str().ok());
    ProducedResponse::Plain(json_answer(
        &exception,
        class_name,
        request_id,
        &pipeline.settings,
    ))
}

fn blocked_source(message: JsonObject) -> SharedSource {
    let chunk = StreamChunk {
        body: message,
        kind: ChunkKind::Plain,
        hidden: JsonObject::new(),
    };
    let items: ItemStream =
        stream::once(async move { Ok::<StreamItem, StreamFailure>(StreamItem::Chunk(chunk)) })
            .boxed();
    SharedSource {
        items,
        snapshot: None,
        buffered: None,
    }
}
