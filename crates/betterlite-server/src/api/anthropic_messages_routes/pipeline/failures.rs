use std::sync::{Arc, Mutex};

use axum::Json as AxumJson;
use axum::http::request::Parts;
use axum::http::{HeaderMap, StatusCode};
use axum::response::IntoResponse as _;
use betterlite_config::sections::settings::JsonValue;
use betterlite_guardrails::guardrail_base::failure::ModifyResponseFailure;
use betterlite_logging::logging_state::LoggingState;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::openai_base_config::Object as JsonMap;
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
use crate::api::anthropic_messages_routes::hooks::{FailedCall, FailureException};
use crate::api::anthropic_messages_routes::key::MessagesKey;
use crate::first_byte_sse::ProducedResponse;
use crate::messages_call::Context;
use crate::messages_first_chunk::answer::first_chunk_answer;
use crate::shared_stream::call::{SharedCall, SharedSource};
use crate::sse_data_generator::types::{ItemStream, StreamFailure};
use crate::stream_chunks::{ChunkKind, StreamChunk, StreamItem};

// what a failure answer reads about the request besides its data
pub(crate) struct RouteRequest {
    pub(crate) key: MessagesKey,
    pub(crate) parts: Parts,
    // base_llm_response_processor.data keeps the logging object once the pre-call built it
    pub(crate) logging: Option<Arc<Mutex<LoggingState>>>,
}

pub(super) async fn fail(
    pipeline: Arc<MessagesPipeline>,
    request: RouteRequest,
    failure: MessagesFailure,
) -> ProducedResponse {
    let MessagesFailure { kind, data } = failure;
    match kind {
        FailureKind::Blocked(block) => blocked(pipeline, request, data, block).await,
        FailureKind::Context(context) => context_error(pipeline, request, data, context).await,
        other @ (FailureKind::Proxy(_) | FailureKind::Http { .. } | FailureKind::Ordinary(_)) => {
            generic_error(pipeline, request, data, other).await
        }
    }
}

async fn blocked(
    pipeline: Arc<MessagesPipeline>,
    request: RouteRequest,
    data: JsonMap,
    block: Box<ModifyResponseFailure>,
) -> ProducedResponse {
    let request_data = guardrail_map(&block.request_data);
    let hooked = pipeline
        .hooks
        .post_call_failure_hook(FailedCall {
            key: &request.key,
            data: &request_data,
            exception: FailureException::ModifyResponse(&block),
            logging: request.logging,
        })
        .await;
    if let Err(error) = hooked {
        tracing::error!(%error, "the blocked response's failure hook failed");
        return ProducedResponse::Plain(
            (StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error").into_response(),
        );
    }
    if data.get("stream") == Some(&JsonValue::Bool(true)) {
        let source = blocked_source(blocked_message(&block));
        let call = SharedCall {
            source,
            key: request.key.auth,
            request_data: guardrail_object(&block.request_data),
            request: None,
        };
        let body = pipeline.streams.serve(call, None).await;
        return first_chunk_answer(body, HeaderMap::new(), None, false).await;
    }
    ProducedResponse::Plain((StatusCode::OK, AxumJson(blocked_message(&block))).into_response())
}

async fn context_error(
    pipeline: Arc<MessagesPipeline>,
    request: RouteRequest,
    data: JsonMap,
    context: Context,
) -> ProducedResponse {
    if context.status >= 500
        && pipeline
            .hooks
            .post_call_failure_hook(FailedCall {
                key: &request.key,
                data: &data,
                exception: FailureException::Other {
                    message: &context.message,
                },
                logging: request.logging,
            })
            .await
            .is_err()
    {
        return ProducedResponse::Plain(
            (StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error").into_response(),
        );
    }
    let request_id = request
        .parts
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
    request: RouteRequest,
    data: JsonMap,
    kind: FailureKind,
) -> ProducedResponse {
    let RouteRequest {
        key,
        parts,
        logging,
    } = request;
    let hooked = pipeline
        .hooks
        .post_call_failure_hook(FailedCall {
            key: &key,
            data: &data,
            exception: failure_exception(&kind),
            logging,
        })
        .await;
    if let Err(error) = hooked {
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
